//! Isolated local Meeting Assistant backend.
//!
//! Captures microphone and system audio on separate channels (`Mic` / `System`),
//! streams each through `dictation-tinyasr --stream`, and writes committed lines
//! directly to a local Markdown file. Intentionally has zero dependency on Dingo
//! runs, rooms, bots, or inbox so meeting speech can never trigger bot commands.

use super::{json_error, query_param, voice_packs, Command, Stdio};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_LIVE_ENTRIES: usize = 500;
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB transcript preview guard
const ECHO_WINDOW_SECS: f64 = 12.0;
const SHORT_ECHO_WINDOW_SECS: f64 = 3.5;

#[derive(Clone, Debug)]
struct MeetingEntry {
    is_mic: bool,
    channel: String,
    start_secs: f64,
    timestamp: String,
    text: String,
}

struct ActiveSession {
    id: String,
    title: String,
    lang: String,
    header: String,
    file_path: PathBuf,
    started_at: Instant,
    last_speech_at: Instant,
    mic_level: u8,
    sys_level: u8,
    mic_capture: Option<Child>,
    sys_capture: Option<Child>,
    reader_handles: Vec<thread::JoinHandle<()>>,
    warning: Option<String>,
    partial_mic: String,
    partial_system: String,
    entries: Vec<MeetingEntry>,
    output_file: Option<fs::File>,
}

fn norm_echo_words(s: &str) -> Vec<String> {
    let mut folded = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'İ' | 'I' | 'ı' => folded.push('i'),
            'Ş' | 'ş' => folded.push('s'),
            'Ğ' | 'ğ' => folded.push('g'),
            'Ü' | 'ü' => folded.push('u'),
            'Ö' | 'ö' => folded.push('o'),
            'Ç' | 'ç' => folded.push('c'),
            'â' | 'Â' => folded.push('a'),
            'î' | 'Î' => folded.push('i'),
            'û' | 'Û' => folded.push('u'),
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    folded.push(lc);
                }
            }
            _ => folded.push(' '),
        }
    }
    folded
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn char_4grams(words: &[String]) -> HashSet<String> {
    let chars: Vec<char> = words.join(" ").chars().collect();
    let mut set = HashSet::new();
    if chars.is_empty() {
        return set;
    }
    if chars.len() < 4 {
        set.insert(chars.into_iter().collect());
        return set;
    }
    for win in chars.windows(4) {
        set.insert(win.iter().collect());
    }
    set
}

fn echo_overlap_score(mic_words: &[String], sys_words: &[String]) -> f64 {
    if mic_words.is_empty() || sys_words.is_empty() {
        return 0.0;
    }
    let sys_set: HashSet<&str> = sys_words.iter().map(String::as_str).collect();
    let sys_pre: HashSet<String> = sys_words
        .iter()
        .filter(|w| w.chars().count() >= 4)
        .map(|w| w.chars().take(4).collect())
        .collect();
    let hits = mic_words
        .iter()
        .filter(|w| {
            sys_set.contains(w.as_str())
                || (w.chars().count() >= 4
                    && sys_pre.contains(&w.chars().take(4).collect::<String>()))
        })
        .count();
    let word_cov = hits as f64 / mic_words.len() as f64;

    let mic_grams = char_4grams(mic_words);
    let sys_grams = char_4grams(sys_words);
    let gram_cov = if mic_grams.is_empty() {
        0.0
    } else {
        mic_grams.intersection(&sys_grams).count() as f64 / mic_grams.len() as f64
    };
    word_cov.max(gram_cov)
}

/// Detects when open-speaker playback bleeds into `Mic` and duplicates nearby `System` speech.
/// Uses a tight window for 1–2 word utterances so short real user replies ("Tamam", "Evet") are kept.
fn is_mic_echo(mic_secs: f64, mic_text: &str, entries: &[MeetingEntry]) -> bool {
    let mic_words = norm_echo_words(mic_text);
    if mic_words.is_empty() {
        return false;
    }
    let short = mic_words.len() <= 2;
    let window = if short {
        SHORT_ECHO_WINDOW_SECS
    } else {
        ECHO_WINDOW_SECS
    };
    let thresh = if short { 0.75 } else { 0.52 };
    let mut sys_words = Vec::new();
    for e in entries {
        if !e.is_mic && (e.start_secs - mic_secs).abs() <= window {
            sys_words.extend(norm_echo_words(&e.text));
        }
    }
    echo_overlap_score(&mic_words, &sys_words) >= thresh
}

fn is_partial_mic_echo(
    now_secs: f64,
    partial_mic: &str,
    partial_system: &str,
    entries: &[MeetingEntry],
) -> bool {
    let mic_words = norm_echo_words(partial_mic);
    if mic_words.len() < 2 {
        return false;
    }
    let mut sys_words = norm_echo_words(partial_system);
    for e in entries.iter().rev() {
        if !e.is_mic && (now_secs - e.start_secs).abs() <= 6.0 {
            sys_words.extend(norm_echo_words(&e.text));
        }
    }
    echo_overlap_score(&mic_words, &sys_words) >= 0.52
}

impl ActiveSession {
    fn rewrite_transcript_file(&mut self) {
        let mut body = self.header.clone();
        for e in &self.entries {
            body.push_str(&format!(
                "- **[{}] {}:** {}\n",
                e.timestamp, e.channel, e.text
            ));
        }
        let tmp = self.file_path.with_extension("md.tmp");
        if fs::write(&tmp, &body).is_ok() && fs::rename(&tmp, &self.file_path).is_ok() {
            self.output_file = OpenOptions::new().append(true).open(&self.file_path).ok();
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    fn record_commit(&mut self, is_mic: bool, label: &str, start_secs: f64, text: &str) {
        let ts = format_mm_ss(start_secs);
        if is_mic {
            if is_mic_echo(start_secs, text, &self.entries) {
                return;
            }
            if let Some(file) = self.output_file.as_mut() {
                let _ = writeln!(file, "- **[{ts}] {label}:** {text}");
                let _ = file.flush();
            }
            self.entries.push(MeetingEntry {
                is_mic: true,
                channel: label.to_owned(),
                start_secs,
                timestamp: ts,
                text: text.to_owned(),
            });
            return;
        }

        // Remote/System channel (labeled `Speaker 1`/`Speaker 2` when speaker ID is installed,
        // or `System` otherwise): add clean loopback transcript, then prune any earlier Mic echo.
        self.entries.push(MeetingEntry {
            is_mic: false,
            channel: label.to_owned(),
            start_secs,
            timestamp: ts.clone(),
            text: text.to_owned(),
        });
        let snapshot = self.entries.clone();
        let before = self.entries.len();
        self.entries.retain(|e| {
            !(e.is_mic
                && (e.start_secs - start_secs).abs() <= ECHO_WINDOW_SECS
                && is_mic_echo(e.start_secs, &e.text, &snapshot))
        });
        if self.entries.len() < before {
            self.rewrite_transcript_file();
        } else if let Some(file) = self.output_file.as_mut() {
            let _ = writeln!(file, "- **[{ts}] {label}:** {text}");
            let _ = file.flush();
        }
    }
}

#[derive(Default)]
struct MeetingState {
    active: Option<ActiveSession>,
    last_file: Option<String>,
    last_error: Option<String>,
}

#[derive(Clone, Debug)]
struct MeetingConfig {
    output_dir: PathBuf,
    lang: String,
    bot_id: Option<String>,
}

fn state() -> &'static Arc<Mutex<MeetingState>> {
    static STATE: OnceLock<Arc<Mutex<MeetingState>>> = OnceLock::new();
    STATE.get_or_init(|| Arc::new(Mutex::new(MeetingState::default())))
}

fn helper_path(file_name: &str) -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.with_file_name(file_name);
    if cfg!(target_os = "macos") && path.parent()?.ends_with("Contents/MacOS") && path.is_file() {
        Some(path)
    } else {
        None
    }
}

fn helper_ok(file_name: &str) -> bool {
    helper_path(file_name).is_some_and(|path| {
        Command::new(path)
            .arg("--check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn default_output_dir() -> PathBuf {
    let home = crate::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents/Dingo/Meetings")
}

fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("meetings.json")
}

fn load_config(data_dir: &Path) -> MeetingConfig {
    let default_dir = default_output_dir();
    let Ok(raw) = fs::read_to_string(config_path(data_dir)) else {
        return MeetingConfig {
            output_dir: default_dir,
            lang: "en".to_owned(),
            bot_id: None,
        };
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return MeetingConfig {
            output_dir: default_dir,
            lang: "en".to_owned(),
            bot_id: None,
        };
    };
    let output_dir = val["output_dir"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or(default_dir);
    let lang = val["lang"]
        .as_str()
        .filter(|c| voice_packs::is_known_stt_lang(c))
        .unwrap_or("en")
        .to_ascii_lowercase();
    let bot_id = val["bot_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    MeetingConfig {
        output_dir,
        lang,
        bot_id,
    }
}

fn save_config(data_dir: &Path, cfg: &MeetingConfig) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("Cannot create data directory: {e}"))?;
    let body = serde_json::json!({
        "output_dir": cfg.output_dir.display().to_string(),
        "lang": cfg.lang,
        "bot_id": cfg.bot_id,
    })
    .to_string();
    let target = config_path(data_dir);
    let tmp = data_dir.join("meetings.json.tmp");
    fs::write(&tmp, body).map_err(|e| format!("Cannot write meetings config: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Cannot save meetings config: {e}")
    })
}

fn format_mm_ss(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let mins = total / 60;
    let rem = total % 60;
    format!("{mins:02}:{rem:02}")
}

fn slugify(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "meeting".to_owned()
    } else {
        trimmed
    }
}

fn extract_heading(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(file);
    reader.read_line(&mut line).ok()?;
    let heading = line.trim().strip_prefix("# ")?.trim();
    if heading.is_empty() {
        None
    } else {
        Some(heading.to_owned())
    }
}

fn find_body_snippet(path: &Path, needle_lower: &str) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_READ_BYTES {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("# ") {
            continue;
        }
        if trimmed.to_lowercase().contains(needle_lower) {
            let clean = trimmed
                .trim_start_matches("- ")
                .replace("**", "")
                .trim()
                .to_owned();
            let snippet: String = clean.chars().take(120).collect();
            return Some(snippet);
        }
    }
    None
}

fn list_recent_files(dir: &Path, search_query: Option<&str>) -> Vec<serde_json::Value> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let needle = search_query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut files: Vec<(u64, String, String, String, u64, Option<String>)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("md") {
                return None;
            }
            let meta = e.metadata().ok()?;
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let name = p.file_name()?.to_string_lossy().into_owned();
            let title =
                extract_heading(&p).unwrap_or_else(|| name.trim_end_matches(".md").to_owned());
            let snippet = if let Some(q) = needle.as_deref() {
                let title_hit = title.to_lowercase().contains(q) || name.to_lowercase().contains(q);
                let body_hit = find_body_snippet(&p, q);
                if !title_hit && body_hit.is_none() {
                    return None;
                }
                body_hit
            } else {
                None
            };
            Some((
                modified,
                name,
                title,
                p.display().to_string(),
                meta.len(),
                snippet,
            ))
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    files
        .into_iter()
        .take(40)
        .map(|(modified, name, title, path, size, snippet)| {
            serde_json::json!({
                "name": name,
                "title": title,
                "path": path,
                "modified": modified,
                "size": size,
                "snippet": snippet,
            })
        })
        .collect()
}

fn utc_parts(epoch_secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil_from_days algorithm (exact Gregorian date, zero deps).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d, hour, minute, second)
}

fn month_short(m: u32) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    }
}

/// Returns `(file_prefix, human_full_date, short_title_stamp)` in local time when available.
fn local_date_labels() -> (String, String, String) {
    if let Ok(out) = Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S|%d %b %Y · %H:%M|%d %b %H:%M")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            let parts: Vec<&str> = s.trim().split('|').collect();
            if parts.len() == 3 && !parts[0].is_empty() {
                return (
                    parts[0].to_owned(),
                    parts[1].to_owned(),
                    parts[2].to_owned(),
                );
            }
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = utc_parts(secs);
    let mon = month_short(m);
    (
        format!("{y:04}-{m:02}-{d:02}_{hh:02}-{mm:02}-{ss:02}"),
        format!("{d:02} {mon} {y:04} · {hh:02}:{mm:02}"),
        format!("{d:02} {mon} {hh:02}:{mm:02}"),
    )
}

struct ChannelSpec<'a> {
    capture_bin: &'a Path,
    asr_bin: &'a Path,
    mode: &'static str,
    channel_label: &'static str,
    lang: &'a str,
    keywords_env: Option<&'a str>,
}

fn spawn_channel(
    spec: ChannelSpec<'_>,
    session_id: String,
    shared: Arc<Mutex<MeetingState>>,
) -> Result<(Child, thread::JoinHandle<()>), String> {
    let mode = spec.mode;
    let channel_label = spec.channel_label;
    let mut capture = Command::new(spec.capture_bin)
        .args(["--mode", mode])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to start {mode} capture: {e}"))?;

    let capture_out = capture
        .stdout
        .take()
        .ok_or_else(|| format!("Missing stdout pipe for {mode} capture"))?;

    let mut asr_cmd = Command::new(spec.asr_bin);
    asr_cmd.args(["--stream", "--lang", spec.lang]);
    if mode == "system" {
        asr_cmd.arg("--diarize");
    }
    if let Some(kw) = spec.keywords_env {
        asr_cmd.env("DINGO_VOICE_KEYWORDS", kw);
    }
    let mut asr = asr_cmd
        .stdin(Stdio::from(capture_out))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            let _ = capture.kill();
            format!("Failed to start speech stream for {mode}: {e}")
        })?;

    let asr_out = asr.stdout.take();
    let handle = thread::spawn(move || {
        if let Some(stdout) = asr_out {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let kind = val["type"].as_str().unwrap_or("");
                let text = val["text"].as_str().unwrap_or("").trim();
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                let Some(active) = guard.active.as_mut() else {
                    break;
                };
                if active.id != session_id {
                    break;
                }
                match kind {
                    "level" => {
                        let lvl = val["level"].as_u64().unwrap_or(0).min(100) as u8;
                        if mode == "mic" {
                            active.mic_level = lvl;
                        } else {
                            active.sys_level = lvl;
                        }
                        if lvl >= 8 {
                            active.last_speech_at = Instant::now();
                        }
                    }
                    "partial" => {
                        if !text.is_empty() {
                            active.last_speech_at = Instant::now();
                        }
                        if mode == "mic" {
                            active.partial_mic = text.to_owned();
                        } else {
                            active.partial_system = text.to_owned();
                        }
                    }
                    "commit" if !text.is_empty() => {
                        active.last_speech_at = Instant::now();
                        let start = val["start"]
                            .as_f64()
                            .unwrap_or_else(|| active.started_at.elapsed().as_secs_f64());
                        let is_mic = mode == "mic";
                        if is_mic {
                            active.partial_mic.clear();
                        } else {
                            active.partial_system.clear();
                        }
                        let label = if !is_mic {
                            val["speaker"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(channel_label)
                        } else {
                            channel_label
                        };
                        active.record_commit(is_mic, label, start, text);
                    }
                    _ => {}
                }
            }
        }
        let _ = asr.wait();
    });

    Ok((capture, handle))
}

/// Explains a `meeting-capture --mode mic` exit code (listed in its `main.swift`).
fn mic_exit_warning(code: Option<i32>) -> &'static str {
    match code {
        Some(6) => {
            "Microphone permission denied. Allow Microphone access for Dingo in System Settings."
        }
        Some(7) => {
            "No microphone is connected, so your voice is not recorded. Connect one, then start a new recording."
        }
        _ => "Microphone capture stopped unexpectedly.",
    }
}

/// Both channels can fail in one meeting, so a second warning joins the first.
fn add_warning(warning: &mut Option<String>, text: &str) {
    match warning {
        Some(existing) => {
            existing.push(' ');
            existing.push_str(text);
        }
        None => *warning = Some(text.to_owned()),
    }
}

pub(super) fn status(data_dir: &Path, query: &str) -> String {
    let search_q = query_param(query, "q");
    let cfg = load_config(data_dir);
    let capture_ok = helper_ok("meeting-capture");
    let asr_ok = helper_ok("dictation-tinyasr");
    let mut missing = Vec::new();
    if !capture_ok {
        missing.push("meeting-capture");
    }
    if !asr_ok {
        missing.push("dictation-tinyasr");
    }

    let installed_languages: Vec<serde_json::Value> = voice_packs::installed_stt_languages()
        .into_iter()
        .map(|(code, label)| serde_json::json!({"code": code, "label": label}))
        .collect();

    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    // Surface permission-denied or runtime exit on BOTH mic and system capture channels.
    if let Some(active) = guard.active.as_mut() {
        if let Some(child) = active.mic_capture.as_mut() {
            if let Ok(Some(exit)) = child.try_wait() {
                add_warning(&mut active.warning, mic_exit_warning(exit.code()));
                active.mic_capture = None;
            }
        }
        if let Some(child) = active.sys_capture.as_mut() {
            if let Ok(Some(exit)) = child.try_wait() {
                if exit.code() == Some(6) {
                    add_warning(
                        &mut active.warning,
                        "System audio permission denied. Allow Screen & System Audio Recording for Dingo in System Settings.",
                    );
                }
                active.sys_capture = None;
            }
        }
    }

    let active_json = guard.active.as_ref().map(|a| {
        let start_idx = a.entries.len().saturating_sub(MAX_LIVE_ENTRIES);
        let entries: Vec<serde_json::Value> = a.entries[start_idx..]
            .iter()
            .map(|e| {
                serde_json::json!({
                    "channel": e.channel,
                    "timestamp": e.timestamp,
                    "text": e.text,
                })
            })
            .collect();
        let elapsed = a.started_at.elapsed().as_secs_f64();
        let visible_partial_mic =
            if is_partial_mic_echo(elapsed, &a.partial_mic, &a.partial_system, &a.entries) {
                ""
            } else {
                a.partial_mic.as_str()
            };
        serde_json::json!({
            "id": a.id,
            "title": a.title,
            "lang": a.lang,
            "file_name": a.file_path.file_name().map(|n| n.to_string_lossy().into_owned()),
            "file_path": a.file_path.display().to_string(),
            "elapsed_secs": elapsed as u64,
            "silent_secs": a.last_speech_at.elapsed().as_secs(),
            "mic_level": a.mic_level,
            "sys_level": a.sys_level,
            "warning": a.warning,
            "partial_mic": visible_partial_mic,
            "partial_system": a.partial_system,
            "entries": entries,
        })
    });

    serde_json::json!({
        "available": capture_ok && asr_ok,
        "missing": missing,
        "output_dir": cfg.output_dir.display().to_string(),
        "lang": cfg.lang,
        "bot_id": cfg.bot_id,
        "installed_languages": installed_languages,
        "custom_words_count": voice_packs::load_custom_words().len(),
        "active": active_json,
        "last_file": guard.last_file,
        "last_error": guard.last_error,
        "recent_files": list_recent_files(&cfg.output_dir, search_q.as_deref()),
    })
    .to_string()
}

fn resolve_meeting_file(
    output_dir: &Path,
    name: &str,
) -> Result<(PathBuf, PathBuf), (u16, String)> {
    if name.is_empty()
        || !name.ends_with(".md")
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return Err((400, json_error("Invalid transcript file name")));
    }
    let Ok(base) = fs::canonicalize(output_dir) else {
        return Err((404, json_error("Meetings folder not found")));
    };
    let candidate = base.join(name);
    let Ok(resolved) = fs::canonicalize(&candidate) else {
        return Err((404, json_error("Transcript file not found")));
    };
    if !resolved.starts_with(&base) || !resolved.is_file() {
        return Err((
            403,
            json_error("Transcript file is outside meetings folder"),
        ));
    }
    Ok((base, resolved))
}

pub(super) fn read_file(data_dir: &Path, query: &str) -> (u16, String) {
    let Some(name) = query_param(query, "name") else {
        return (400, json_error("Missing transcript file name"));
    };
    let cfg = load_config(data_dir);
    let (_, resolved) = match resolve_meeting_file(&cfg.output_dir, &name) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        return (404, json_error("Transcript file not found"));
    };
    if meta.len() > MAX_READ_BYTES {
        return (413, json_error("Transcript file is too large to preview"));
    }
    let Ok(content) = fs::read_to_string(&resolved) else {
        return (500, json_error("Cannot read transcript file"));
    };
    let title =
        extract_heading(&resolved).unwrap_or_else(|| name.trim_end_matches(".md").to_owned());
    (
        200,
        serde_json::json!({
            "name": name,
            "title": title,
            "path": resolved.display().to_string(),
            "content": content,
        })
        .to_string(),
    )
}

pub(super) fn pick_folder(data_dir: &Path) -> (u16, String) {
    if !cfg!(target_os = "macos") {
        return (
            501,
            json_error("Native folder picker is supported on macOS"),
        );
    }
    let out = match Command::new("osascript")
        .args([
            "-e",
            r#"POSIX path of (choose folder with prompt "Choose Meetings folder")"#,
        ])
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(e) => return (500, json_error(&format!("Cannot open folder picker: {e}"))),
    };
    if !out.status.success() {
        return (200, serde_json::json!({"cancelled": true}).to_string());
    }
    let chosen = String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches('/')
        .to_owned();
    if chosen.is_empty() {
        return (200, serde_json::json!({"cancelled": true}).to_string());
    }
    let mut cfg = load_config(data_dir);
    cfg.output_dir = PathBuf::from(&chosen);
    if let Err(err) = save_config(data_dir, &cfg) {
        return (500, json_error(&err));
    }
    (200, status(data_dir, ""))
}

pub(super) fn reveal(data_dir: &Path, body: &str) -> (u16, String) {
    let cfg = load_config(data_dir);
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let target = if let Some(name) = parsed["name"].as_str().filter(|s| !s.is_empty()) {
        match resolve_meeting_file(&cfg.output_dir, name) {
            Ok((_, resolved)) => (true, resolved),
            Err(err) => return err,
        }
    } else {
        let _ = fs::create_dir_all(&cfg.output_dir);
        (false, cfg.output_dir)
    };
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        if target.0 {
            cmd.arg("-R");
        }
        let _ = cmd
            .arg(&target.1)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = target;
    (200, serde_json::json!({"ok": true}).to_string())
}

pub(super) fn rename_meeting(data_dir: &Path, body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let Some(name) = val["name"].as_str() else {
        return (400, json_error("Missing meeting name"));
    };
    let new_title = val["title"].as_str().map(str::trim).unwrap_or("");
    if new_title.is_empty() || new_title.chars().count() > 120 {
        return (400, json_error("Enter a title (1–120 characters)"));
    }
    let cfg = load_config(data_dir);
    let (base, resolved) = match resolve_meeting_file(&cfg.output_dir, name) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .active
            .as_ref()
            .is_some_and(|a| a.file_path == resolved)
        {
            return (
                409,
                json_error("Stop recording before renaming this meeting"),
            );
        }
    }
    let Ok(content) = fs::read_to_string(&resolved) else {
        return (500, json_error("Cannot read transcript file"));
    };
    let updated = if let Some(pos) = content.find('\n') {
        if content[..pos].trim_start().starts_with("# ") {
            format!("# {new_title}{}", &content[pos..])
        } else {
            format!("# {new_title}\n\n{content}")
        }
    } else if content.trim_start().starts_with("# ") {
        format!("# {new_title}\n")
    } else {
        format!("# {new_title}\n\n{content}")
    };

    // Preserve timestamp prefix (`YYYY-MM-DD_HH-MM-SS_` or `meeting-..._`) when updating slug.
    let prefix = name.rfind('_').map(|i| &name[..=i]).unwrap_or("");
    let candidate_name = format!("{prefix}{}.md", slugify(new_title));
    let mut final_name = name.to_owned();
    let mut final_path = resolved.clone();
    if candidate_name != name {
        let candidate_path = base.join(&candidate_name);
        if !candidate_path.exists() {
            final_name = candidate_name;
            final_path = candidate_path;
        }
    }
    let tmp = final_path.with_extension("md.tmp");
    if let Err(e) = fs::write(&tmp, &updated) {
        return (
            500,
            json_error(&format!("Cannot write renamed meeting: {e}")),
        );
    }
    if let Err(e) = fs::rename(&tmp, &final_path) {
        let _ = fs::remove_file(&tmp);
        return (
            500,
            json_error(&format!("Cannot save renamed meeting: {e}")),
        );
    }
    if final_path != resolved {
        let _ = fs::remove_file(&resolved);
    }
    (
        200,
        serde_json::json!({
            "ok": true,
            "name": final_name,
            "title": new_title,
            "path": final_path.display().to_string(),
            "content": updated,
        })
        .to_string(),
    )
}

pub(super) fn delete_meeting(data_dir: &Path, body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let Some(name) = val["name"].as_str() else {
        return (400, json_error("Missing meeting name"));
    };
    let cfg = load_config(data_dir);
    let (_, resolved) = match resolve_meeting_file(&cfg.output_dir, name) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .active
            .as_ref()
            .is_some_and(|a| a.file_path == resolved)
        {
            return (
                409,
                json_error("Stop recording before deleting this meeting"),
            );
        }
    }
    if let Err(e) = fs::remove_file(&resolved) {
        return (500, json_error(&format!("Cannot delete meeting: {e}")));
    }
    (200, status(data_dir, ""))
}

pub(super) fn rename_speaker(data_dir: &Path, body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let Some(name) = val["name"].as_str() else {
        return (400, json_error("Missing meeting name"));
    };
    let from = val["from"].as_str().map(str::trim).unwrap_or("");
    let to = val["to"].as_str().map(str::trim).unwrap_or("");
    if from.is_empty() || to.is_empty() || to.chars().count() > 48 || to.contains(['\n', '\r', '*'])
    {
        return (
            400,
            json_error("Enter a valid speaker name (1–48 characters)"),
        );
    }
    let cfg = load_config(data_dir);
    let (_, resolved) = match resolve_meeting_file(&cfg.output_dir, name) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let Ok(content) = fs::read_to_string(&resolved) else {
        return (500, json_error("Cannot read transcript file"));
    };
    let needle = format!("] {from}:**");
    let replacement = format!("] {to}:**");
    let mut updated = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        if line.starts_with("- **[") && line.contains(&needle) {
            updated.push_str(&line.replacen(&needle, &replacement, 1));
        } else {
            updated.push_str(line);
        }
    }
    let tmp = resolved.with_extension("md.tmp");
    if let Err(e) = fs::write(&tmp, &updated) {
        return (500, json_error(&format!("Cannot write transcript: {e}")));
    }
    if let Err(e) = fs::rename(&tmp, &resolved) {
        let _ = fs::remove_file(&tmp);
        return (500, json_error(&format!("Cannot save transcript: {e}")));
    }
    let title =
        extract_heading(&resolved).unwrap_or_else(|| name.trim_end_matches(".md").to_owned());
    (
        200,
        serde_json::json!({
            "ok": true,
            "name": name,
            "title": title,
            "path": resolved.display().to_string(),
            "content": updated,
        })
        .to_string(),
    )
}

pub(super) fn add_bookmark(data_dir: &Path, body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let text = val["text"].as_str().map(str::trim).unwrap_or("");
    if text.is_empty() || text.chars().count() > 500 {
        return (400, json_error("Enter a note (1–500 characters)"));
    }
    let single_line = text.replace(['\n', '\r'], " ");
    {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return (409, json_error("No active recording"));
        };
        let secs = active.started_at.elapsed().as_secs_f64();
        let ts = format_mm_ss(secs);
        if let Some(file) = active.output_file.as_mut() {
            let _ = writeln!(file, "- **[{ts}] Note:** {single_line}");
            let _ = file.flush();
        }
        active.entries.push(MeetingEntry {
            is_mic: true,
            channel: "Note".to_owned(),
            start_secs: secs,
            timestamp: ts,
            text: single_line,
        });
    }
    (200, status(data_dir, ""))
}

pub(super) fn update_settings(data_dir: &Path, body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let mut cfg = load_config(data_dir);
    if let Some(dir) = val["output_dir"].as_str().map(str::trim) {
        if !dir.is_empty() {
            let expanded = if let Some(rest) = dir.strip_prefix("~/") {
                crate::home_dir()
                    .map(|h| h.join(rest))
                    .unwrap_or_else(|| PathBuf::from(dir))
            } else {
                PathBuf::from(dir)
            };
            cfg.output_dir = expanded;
        }
    }
    if let Some(requested_lang) = val["lang"].as_str() {
        if voice_packs::is_known_stt_lang(requested_lang) {
            cfg.lang = requested_lang.to_ascii_lowercase();
        } else {
            return (400, json_error("Unsupported meeting language"));
        }
    }
    if let Some(bot_val) = val.get("bot_id") {
        cfg.bot_id = bot_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    if let Err(err) = save_config(data_dir, &cfg) {
        return (500, json_error(&err));
    }
    (200, status(data_dir, ""))
}

pub(super) fn start(data_dir: &Path, body: &str) -> (u16, String) {
    let Some(capture_bin) = helper_path("meeting-capture") else {
        return (503, json_error("Meeting capture helper is unavailable"));
    };
    let Some(asr_bin) = helper_path("dictation-tinyasr") else {
        return (
            503,
            json_error("Install a speech language in Settings → Voice first"),
        );
    };

    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let mut cfg = load_config(data_dir);
    if let Some(req_lang) = parsed["lang"].as_str() {
        if voice_packs::is_known_stt_lang(req_lang) {
            cfg.lang = req_lang.to_ascii_lowercase();
        }
    }
    if let Some(dir) = parsed["output_dir"].as_str().map(str::trim) {
        if !dir.is_empty() {
            cfg.output_dir = PathBuf::from(dir);
        }
    }
    let (id, human_date, short_stamp) = local_date_labels();
    let title = parsed["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Meeting · {short_stamp}"));

    {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if guard.active.is_some() {
            return (409, json_error("A meeting recording is already active"));
        }
    }

    if let Err(err) = fs::create_dir_all(&cfg.output_dir) {
        return (
            500,
            json_error(&format!("Cannot create meetings output folder: {err}")),
        );
    }
    let file_name = format!("{id}_{}.md", slugify(&title));
    let file_path = cfg.output_dir.join(file_name);
    let mut output_file = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&file_path)
    {
        Ok(f) => f,
        Err(err) => {
            return (
                500,
                json_error(&format!("Cannot create transcript file: {err}")),
            );
        }
    };
    let header = format!("# {title}\n\n*{human_date}*\n\n");
    let _ = output_file.write_all(header.as_bytes());
    let _ = output_file.flush();

    let extra_keywords = parsed["keywords"]
        .as_str()
        .map(voice_packs::parse_custom_words)
        .unwrap_or_default();
    let keywords_env = voice_packs::keywords_env_value(&extra_keywords);

    let shared = state().clone();
    let (mic_child, mic_handle) = match spawn_channel(
        ChannelSpec {
            capture_bin: &capture_bin,
            asr_bin: &asr_bin,
            mode: "mic",
            channel_label: "You",
            lang: &cfg.lang,
            keywords_env: keywords_env.as_deref(),
        },
        id.clone(),
        shared.clone(),
    ) {
        Ok(pair) => pair,
        Err(err) => return (500, json_error(&err)),
    };
    let mut reader_handles = vec![mic_handle];
    let sys_child = match spawn_channel(
        ChannelSpec {
            capture_bin: &capture_bin,
            asr_bin: &asr_bin,
            mode: "system",
            channel_label: "Others",
            lang: &cfg.lang,
            keywords_env: keywords_env.as_deref(),
        },
        id.clone(),
        shared,
    ) {
        Ok((child, handle)) => {
            reader_handles.push(handle);
            Some(child)
        }
        Err(_) => None,
    };

    let now = Instant::now();
    {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.last_error = None;
        guard.active = Some(ActiveSession {
            id,
            title,
            lang: cfg.lang,
            header,
            file_path,
            started_at: now,
            last_speech_at: now,
            mic_level: 0,
            sys_level: 0,
            mic_capture: Some(mic_child),
            sys_capture: sys_child,
            reader_handles,
            warning: None,
            partial_mic: String::new(),
            partial_system: String::new(),
            entries: Vec::new(),
            output_file: Some(output_file),
        });
    }
    (200, status(data_dir, ""))
}

fn stop_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) fn stop(data_dir: &Path) -> (u16, String) {
    // Take capture children + reader handles FIRST while keeping `active` alive in state,
    // so final `commit` events flushed by `dictation-tinyasr --stream` on EOF still write to the file!
    let (mut mic, mut sys, handles) = {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return (200, status(data_dir, ""));
        };
        (
            active.mic_capture.take(),
            active.sys_capture.take(),
            std::mem::take(&mut active.reader_handles),
        )
    };
    if let Some(c) = mic.as_mut() {
        stop_child(c);
    }
    if let Some(c) = sys.as_mut() {
        stop_child(c);
    }
    for handle in handles {
        let _ = handle.join();
    }
    {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut finished) = guard.active.take() {
            if let Some(file) = finished.output_file.as_mut() {
                let _ = file.flush();
            }
            guard.last_file = Some(finished.file_path.display().to_string());
        }
    }
    (200, status(data_dir, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_titles_and_formats_timestamps() {
        assert_eq!(slugify("Weekly Sync / Q4 Plan!"), "weekly-sync-q4-plan");
        assert_eq!(slugify("!!!"), "meeting");
        assert_eq!(format_mm_ss(0.0), "00:00");
        assert_eq!(format_mm_ss(125.9), "02:05");
        assert_eq!(utc_parts(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_parts(1_766_350_000), (2025, 12, 21, 20, 46, 40));
    }

    #[test]
    fn a_missing_microphone_does_not_hide_the_system_audio_warning() {
        let mut warning = None;
        add_warning(&mut warning, mic_exit_warning(Some(7)));
        add_warning(&mut warning, "System audio permission denied.");
        let text = warning.unwrap();
        assert!(text.starts_with("No microphone is connected"), "{text}");
        assert!(text.ends_with("System audio permission denied."), "{text}");
        assert!(mic_exit_warning(Some(6)).contains("permission denied"));
        assert!(mic_exit_warning(None).contains("unexpectedly"));
    }

    #[test]
    fn settings_roundtrip_and_dynamic_languages() {
        let tmp = std::env::temp_dir().join(format!("dingo-meetings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(update_settings(&tmp, r#"{"lang":"xx"}"#).0, 400);
        assert_eq!(
            update_settings(
                &tmp,
                r#"{"lang":"es","output_dir":"/tmp/dm","bot_id":"mimo"}"#
            )
            .0,
            200
        );
        let cfg = load_config(&tmp);
        assert_eq!(cfg.output_dir, PathBuf::from("/tmp/dm"));
        assert_eq!(cfg.lang, "es");
        assert_eq!(cfg.bot_id.as_deref(), Some("mimo"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_file_serves_valid_markdown_and_blocks_traversal() {
        let tmp = std::env::temp_dir().join(format!("dingo-meetings-read-{}", std::process::id()));
        let out = tmp.join("out");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&out).unwrap();
        let cfg = MeetingConfig {
            output_dir: out.clone(),
            lang: "en".to_owned(),
            bot_id: None,
        };
        save_config(&tmp, &cfg).unwrap();
        fs::write(
            out.join("demo.md"),
            "# Demo Sync\n\n- **[00:01] Mic:** Hello\n",
        )
        .unwrap();

        assert_eq!(read_file(&tmp, "name=../secret.md").0, 400);
        assert_eq!(read_file(&tmp, "name=demo.txt").0, 400);
        let (code, body) = read_file(&tmp, "name=demo.md");
        assert_eq!(code, 200);
        assert!(body.contains("Demo Sync"));
        assert!(body.contains("Hello"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn suppresses_speaker_bleed_in_both_orders_and_keeps_real_mic() {
        let tmp = std::env::temp_dir().join(format!("dingo-meetings-echo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("echo.md");
        let header = "# Echo Test\n\n## Transcript\n\n".to_owned();
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(header.as_bytes()).unwrap();

        let mut session = ActiveSession {
            id: "test".into(),
            title: "Echo Test".into(),
            lang: "tr".into(),
            header,
            file_path: path.clone(),
            started_at: Instant::now(),
            last_speech_at: Instant::now(),
            mic_level: 0,
            sys_level: 0,
            mic_capture: None,
            sys_capture: None,
            reader_handles: Vec::new(),
            warning: None,
            partial_mic: String::new(),
            partial_system: String::new(),
            entries: Vec::new(),
            output_file: Some(f),
        };

        // 1. Mic arrives BEFORE System (labeled Speaker 1 when diarization is active): retroactively pruned.
        session.record_commit(
            true,
            "Mic",
            0.0,
            "Planlamayi burada takip ederken bu kucuk ana baslikla takip ediyoruz.",
        );
        session.record_commit(
            false,
            "Speaker 1",
            0.4,
            "Planlamayı burada takip ederken üç ana başlıkta takip ediyoruz.",
        );
        assert_eq!(session.entries.len(), 1);
        assert_eq!(session.entries[0].channel, "Speaker 1");

        // 2. Split System segments followed by 1 merged Mic bleed: dropped immediately.
        session.record_commit(false, "Speaker 2", 8.0, "Alpha var.");
        session.record_commit(
            false,
            "Speaker 2",
            10.0,
            "Beta, Gamma, Delta gibi çeşitli servisleri yakından takip ediyoruz.",
        );
        session.record_commit(
            true,
            "Mic",
            8.2,
            "Alpha var, Betta, Gama, Delta gibi çeşitli servisleri yakından takip ediyoruz.",
        );
        assert_eq!(session.entries.len(), 3);

        // 3. Real user interjection + short real reply are preserved.
        session.record_commit(
            true,
            "Mic",
            15.0,
            "Bir saniye arkadaşlar, sürüm tarihini haftaya mı alıyoruz?",
        );
        session.record_commit(true, "Mic", 20.0, "Tamam.");
        assert_eq!(session.entries.len(), 5);
        assert_eq!(session.entries[3].channel, "Mic");
        assert_eq!(session.entries[4].channel, "Mic");

        // Verify disk Markdown was rewritten cleanly with Speaker 1 / Speaker 2 labels and zero echoed Mic lines.
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("kucuk ana"));
        assert!(!disk.contains("Betta, Gama"));
        assert!(disk.contains("- **[00:00] Speaker 1:** Planlamayı"));
        assert!(disk.contains("- **[00:08] Speaker 2:** Alpha var."));
        assert!(disk.contains("sürüm tarihini haftaya mı alıyoruz?"));
        assert!(disk.contains("- **[00:20] Mic:** Tamam."));

        // Live partial echo suppression.
        assert!(is_partial_mic_echo(
            11.0,
            "çeşitli servisleri yakından takip",
            "çeşitli servisleri yakından takip ediyoruz",
            &session.entries
        ));
        assert!(!is_partial_mic_echo(
            16.0,
            "bütçeyi yarın kontrol edelim",
            "çeşitli servisleri yakından takip ediyoruz",
            &session.entries
        ));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn renames_meeting_speakers_searches_body_and_deletes_safely() {
        let tmp = std::env::temp_dir().join(format!("dingo-meetings-ops-{}", std::process::id()));
        let out = tmp.join("out");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&out).unwrap();
        save_config(
            &tmp,
            &MeetingConfig {
                output_dir: out.clone(),
                lang: "tr".to_owned(),
                bot_id: None,
            },
        )
        .unwrap();
        let orig = "2026-12-22_18-00-00_meeting.md";
        fs::write(
            out.join(orig),
            "# Meeting\n\n*22 Dec 2026 · 18:00*\n\n- **[00:01] Speaker 1:** Roadmap hedefini güncelliyoruz.\n- **[00:05] Speaker 2:** Tamam.\n",
        )
        .unwrap();

        // Cross-meeting body search finds keyword with snippet
        let hits = list_recent_files(&out, Some("roadmap"));
        assert_eq!(hits.len(), 1);
        assert!(hits[0]["snippet"].as_str().unwrap().contains("Roadmap"));

        // Rename speaker replaces only matching speaker labels
        let (rc, body) = rename_speaker(
            &tmp,
            r#"{"name":"2026-12-22_18-00-00_meeting.md","from":"Speaker 1","to":"Alex"}"#,
        );
        assert_eq!(rc, 200);
        assert!(body.contains("] Alex:** Roadmap"));
        assert!(body.contains("] Speaker 2:** Tamam."));

        // Rename meeting updates heading and slug
        let (rc, body) = rename_meeting(
            &tmp,
            r#"{"name":"2026-12-22_18-00-00_meeting.md","title":"Roadmap Review"}"#,
        );
        assert_eq!(rc, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let new_name = parsed["name"].as_str().unwrap().to_owned();
        assert_eq!(new_name, "2026-12-22_18-00-00_roadmap-review.md");
        assert!(out.join(&new_name).is_file());
        assert!(!out.join(orig).exists());

        // Delete removes file cleanly
        let (rc, _) = delete_meeting(&tmp, &serde_json::json!({"name": new_name}).to_string());
        assert_eq!(rc, 200);
        assert!(!out.join(&new_name).exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}
