//! Isolated local Meeting Assistant backend.
//!
//! Captures microphone and system audio on separate channels (`Mic` / `System`),
//! streams each through `dictation-tinyasr --stream`, and writes committed lines
//! directly to a local Markdown file. Intentionally has zero dependency on Dingo
//! runs, rooms, bots, or inbox so meeting speech can never trigger bot commands.

use super::{
    dictation::{helper_command, helper_path},
    json_error, query_param, voice_packs, Command, Stdio,
};
mod attach;

use dingo_core::notify::{self, NotificationEvent};
use dingo_core::private_chat::ATTACHMENTS_REFUSED;
use dingo_core::private_view::is_private;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const MAX_LIVE_ENTRIES: usize = 500;
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB transcript preview guard
const ECHO_WINDOW_SECS: f64 = 12.0;
const SHORT_ECHO_WINDOW_SECS: f64 = 3.5;
/// The label of a line that the user typed.
const NOTE: &str = "Note";

#[derive(Clone, Debug)]
struct MeetingEntry {
    is_mic: bool,
    /// Who the recorder heard, such as `Others` or `Speaker 1`. See `ActiveSession::name_of`.
    label: String,
    start_secs: f64,
    timestamp: String,
    text: String,
}

/// One side of the meeting: a recorder, and speech recognition that hears what it records.
#[derive(Default)]
struct Channel {
    level: u8,
    /// Whether it ever delivered a sound.
    heard: bool,
    partial: String,
    capture: Option<Child>,
    /// Ends with speech recognition, and says whether that ended as it should.
    reader: Option<thread::JoinHandle<bool>>,
    /// Why this side is not recorded any more.
    fault: Option<&'static str>,
}

impl Channel {
    /// Speech recognition ends when it hears nothing more, so its end is the end of this side,
    /// whichever of the two programs was the first.
    fn look_for_fault(&mut self, is_mic: bool) {
        let Some(reader) = self.reader.take_if(|reader| reader.is_finished()) else {
            return;
        };
        let understood = reader.join().unwrap_or(false);
        let capture = self.capture.take().and_then(|mut capture| {
            // It has nobody left to record for. If it has ended already, this keeps its own code.
            let ended = capture.try_wait().ok().flatten();
            if ended.is_none() {
                let _ = capture.kill();
                let _ = capture.wait();
            }
            ended
        });
        let code = capture.and_then(|exit| exit.code());
        self.fault = Some(if understood || matches!(code, Some(6 | 7)) {
            capture_warning(is_mic, code, cfg!(windows))
        } else {
            recognition_warning(is_mic)
        });
        self.level = 0;
        self.partial.clear();
    }
}

/// The meeting that is being recorded. Nothing else writes to its file.
struct ActiveSession {
    id: String,
    title: String,
    lang: String,
    recorded_on: String,
    /// The names that the user gave to labels.
    names: HashMap<String, String>,
    file_path: PathBuf,
    started_at: Instant,
    last_speech_at: Instant,
    mic: Channel,
    system: Channel,
    /// The user has ended the recording, so its programs end too.
    stopping: bool,
    /// The warnings that the user has got. Each comes once.
    told: Vec<&'static str>,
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
    fn channel(&mut self, is_mic: bool) -> &mut Channel {
        if is_mic {
            &mut self.mic
        } else {
            &mut self.system
        }
    }

    /// What the user has to know, and what can be done about it.
    fn warnings(&self) -> Vec<&'static str> {
        let elapsed = self.started_at.elapsed();
        let waits = |channel: &Channel| channel.capture.is_some() && !channel.heard;
        let quiet = [
            silent_mic_warning(waits(&self.mic), elapsed),
            silent_system_warning(waits(&self.system) && cfg!(target_os = "macos"), elapsed),
        ];
        let faults = [self.mic.fault, self.system.fault];
        faults.into_iter().chain(quiet).flatten().collect()
    }

    /// The warnings that are new since the last call.
    fn news(&mut self) -> Vec<&'static str> {
        if self.stopping {
            return Vec::new();
        }
        self.mic.look_for_fault(true);
        self.system.look_for_fault(false);
        let mut news = self.warnings();
        news.retain(|warning| !self.told.contains(warning));
        self.told.extend(&news);
        news
    }

    fn name_of<'a>(&'a self, label: &'a str) -> &'a str {
        self.names.get(label).map_or(label, String::as_str)
    }

    fn line(&self, entry: &MeetingEntry) -> String {
        let name = self.name_of(&entry.label);
        format!("- **[{}] {name}:** {}\n", entry.timestamp, entry.text)
    }

    fn text(&self) -> String {
        let lines: String = self.entries.iter().map(|entry| self.line(entry)).collect();
        header(&self.title, &self.recorded_on) + &lines
    }

    /// Writes the whole meeting to `path`, which replaces the file so far. If that fails, the file
    /// is as it was before.
    fn save_as(&mut self, path: PathBuf) -> std::io::Result<()> {
        // Windows does not replace a file on every disk while it is open.
        self.output_file = None;
        let saved = replace_file(&path, &self.text());
        if saved.is_ok() && path != self.file_path {
            let _ = fs::remove_file(&self.file_path);
            self.file_path = path;
        }
        self.output_file = OpenOptions::new().append(true).open(&self.file_path).ok();
        saved
    }

    /// Adds the last entry to the file.
    fn append_last(&mut self) {
        let Some(line) = self.entries.last().map(|entry| self.line(entry)) else {
            return;
        };
        let added = self
            .output_file
            .as_mut()
            .is_some_and(|file| file.write_all(line.as_bytes()).is_ok());
        if !added {
            let _ = self.save_as(self.file_path.clone());
        }
    }

    /// Everybody who is called `from` is called `to` from now on, in the lines so far and in
    /// those that follow.
    fn rename_speaker(&mut self, from: &str, to: &str) -> std::io::Result<()> {
        let before = self.names.clone();
        let mut labels: Vec<String> = self.entries.iter().map(|e| e.label.clone()).collect();
        labels.extend(before.keys().cloned());
        labels.push(from.to_owned());
        labels.retain(|label| self.name_of(label) == from);
        self.names
            .extend(labels.into_iter().map(|label| (label, to.to_owned())));
        self.save_as(self.file_path.clone())
            .inspect_err(|_| self.names = before)
    }

    fn rename(&mut self, title: &str, path: PathBuf) -> std::io::Result<()> {
        let before = std::mem::replace(&mut self.title, title.to_owned());
        self.save_as(path).inspect_err(|_| self.title = before)
    }

    fn add_note(&mut self, text: String) {
        let secs = self.started_at.elapsed().as_secs_f64();
        self.push(true, NOTE, secs, text);
        self.append_last();
    }

    fn push(&mut self, is_mic: bool, label: &str, start_secs: f64, text: String) {
        self.entries.push(MeetingEntry {
            is_mic,
            label: label.to_owned(),
            start_secs,
            timestamp: format_mm_ss(start_secs),
            text,
        });
    }

    /// Takes in what speech recognition says about one side.
    fn hear(&mut self, is_mic: bool, event: &serde_json::Value) {
        let text = event["text"].as_str().unwrap_or("").trim();
        match event["type"].as_str() {
            Some("level") => {
                let level = event["level"].as_u64().unwrap_or(0).min(100) as u8;
                let channel = self.channel(is_mic);
                channel.level = level;
                channel.heard |= level > 0;
                if level >= 8 {
                    self.last_speech_at = Instant::now();
                }
            }
            Some("partial") => {
                if !text.is_empty() {
                    self.last_speech_at = Instant::now();
                }
                self.channel(is_mic).partial = text.to_owned();
            }
            Some("commit") if !text.is_empty() => {
                self.last_speech_at = Instant::now();
                let start = event["start"]
                    .as_f64()
                    .unwrap_or_else(|| self.started_at.elapsed().as_secs_f64());
                self.channel(is_mic).partial.clear();
                let speaker = event["speaker"].as_str().filter(|s| !s.trim().is_empty());
                let label = if is_mic {
                    "You"
                } else {
                    speaker.unwrap_or("Others")
                };
                self.record_commit(is_mic, label, start, text);
            }
            _ => {}
        }
    }

    fn record_commit(&mut self, is_mic: bool, label: &str, start_secs: f64, text: &str) {
        if is_mic && is_mic_echo(start_secs, text, &self.entries) {
            return;
        }
        self.push(is_mic, label, start_secs, text.to_owned());
        if !is_mic {
            // The other side is heard cleanly here, so what the microphone heard of it goes.
            let snapshot = self.entries.clone();
            self.entries.retain(|e| {
                !(e.is_mic
                    && (e.start_secs - start_secs).abs() <= ECHO_WINDOW_SECS
                    && is_mic_echo(e.start_secs, &e.text, &snapshot))
            });
            if self.entries.len() < snapshot.len() && self.save_as(self.file_path.clone()).is_ok() {
                return;
            }
        }
        self.append_last();
    }
}

fn header(title: &str, recorded_on: &str) -> String {
    format!("# {title}\n\n*{recorded_on}*\n\n")
}

/// Writes `text` to `path` in one step, so that nobody finds half a file.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("md.tmp");
    fs::write(&tmp, text)
        .and_then(|()| fs::rename(&tmp, path))
        .inspect_err(|_| drop(fs::remove_file(&tmp)))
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

pub(super) fn recording() -> bool {
    let guard = lock();
    guard.active.is_some()
}

/// Recording a meeting needs `meeting-capture`, which exists for macOS and Windows.
pub(super) const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

fn helper_ok(file_name: &str) -> bool {
    helper_command(file_name).is_some_and(|mut command| {
        command
            .arg("--check")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn default_output_dir() -> PathBuf {
    let home = crate::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents").join("Dingo").join("Meetings")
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
    heading(&line).map(str::to_owned)
}

fn heading(line: &str) -> Option<&str> {
    let title = line.trim().strip_prefix("# ")?.trim();
    (!title.is_empty()).then_some(title)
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

#[cfg(any(not(windows), test))]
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

/// Returns `(file_prefix, human_full_date, short_title_stamp)`.
fn date_labels(
    (y, m, d): (i64, u32, u32),
    (hh, mm, ss): (u64, u64, u64),
) -> (String, String, String) {
    let mon = month_short(m);
    (
        format!("{y:04}-{m:02}-{d:02}_{hh:02}-{mm:02}-{ss:02}"),
        format!("{d:02} {mon} {y:04} · {hh:02}:{mm:02}"),
        format!("{d:02} {mon} {hh:02}:{mm:02}"),
    )
}

/// Windows has no `date` program, and UTC would put the wrong hour on every meeting.
#[cfg(windows)]
fn local_date_labels() -> (String, String, String) {
    #[link(name = "kernel32")]
    extern "system" {
        // SYSTEMTIME: year, month, day of week, day, hour, minute, second, milliseconds.
        fn GetLocalTime(time: *mut [u16; 8]);
    }
    let mut time = [0u16; 8];
    // SAFETY: `time` has the size and layout of a SYSTEMTIME, which this call only fills.
    unsafe { GetLocalTime(&mut time) };
    let [y, m, _, d, hh, mm, ss, _] = time;
    date_labels(
        (y.into(), m.into(), d.into()),
        (hh.into(), mm.into(), ss.into()),
    )
}

/// Local time when `date` is available.
#[cfg(not(windows))]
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
    let secs = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = utc_parts(secs);
    date_labels((y, m, d), (hh, mm, ss))
}

/// The two programs of one side: the recorder, and speech recognition.
fn channel_programs(
    capture_bin: &Path,
    is_mic: bool,
    lang: &str,
    keywords: Option<&str>,
) -> Option<(Command, Command)> {
    let mode = if is_mic { "mic" } else { "system" };
    let mut capture = Command::new(capture_bin);
    capture.args(["--mode", mode]).stderr(Stdio::null());
    let mut recognition = helper_command("dictation-tinyasr")?;
    recognition.args(["--stream", "--lang", lang]);
    if !is_mic {
        recognition.arg("--diarize");
    }
    if let Some(keywords) = keywords {
        recognition.env("DINGO_VOICE_KEYWORDS", keywords);
    }
    Some((capture, recognition))
}

/// Starts one side of the meeting `id`, whose lines go to the recording in `shared`.
fn start_channel(
    programs: Option<(Command, Command)>,
    is_mic: bool,
    id: &str,
    shared: Arc<Mutex<MeetingState>>,
) -> Channel {
    connect(programs, is_mic, id.to_owned(), shared).unwrap_or_else(|| Channel {
        fault: Some(capture_warning(is_mic, None, cfg!(windows))),
        ..Channel::default()
    })
}

fn connect(
    programs: Option<(Command, Command)>,
    is_mic: bool,
    id: String,
    shared: Arc<Mutex<MeetingState>>,
) -> Option<Channel> {
    let (mut capture, mut recognition) = programs?;
    let mut capture = capture
        // The Windows recorder records until its stdin closes, see `stop_child`.
        .stdin(if cfg!(windows) {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let heard = capture.stdout.take().map(|sound| {
        recognition
            .stdin(Stdio::from(sound))
            .stdout(Stdio::piped())
            .spawn()
    });
    // `recognition` holds the sound of the recorder until it is gone.
    drop(recognition);
    let Some(Ok(mut recognition)) = heard else {
        stop_child(&mut capture);
        return None;
    };
    let lines = recognition.stdout.take()?;
    let reader = thread::spawn(move || {
        for line in BufReader::new(lines).lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let mut meetings = shared.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = meetings.active.as_mut().filter(|active| active.id == id) else {
                break;
            };
            active.hear(is_mic, &event);
        }
        recognition.wait().is_ok_and(|exit| exit.success())
    });
    Some(Channel {
        capture: Some(capture),
        reader: Some(reader),
        ..Channel::default()
    })
}

/// Tells the user what goes wrong with the meeting `id`, also when no page of Dingo is open.
fn watch(data_dir: PathBuf, id: String) {
    thread::spawn(move || loop {
        let news = match lock().active.as_mut().filter(|active| active.id == id) {
            Some(active) => active.news(),
            None => return,
        };
        for warning in news {
            let detail = warning.to_owned();
            notify::dispatch(&data_dir, NotificationEvent::MeetingProblem { detail });
        }
        thread::sleep(Duration::from_secs(1));
    });
}

/// What to tell the user when a recorder ended by itself. Code 6 means that the system denied it,
/// 7 that there is no microphone.
fn capture_warning(is_mic: bool, code: Option<i32>, windows: bool) -> &'static str {
    match (is_mic, code) {
        (true, Some(6)) if windows => {
            "Your voice is not being recorded, because microphone access is off. In Windows Settings, under Privacy & security > Microphone, let desktop apps access your microphone. Then start a new recording."
        }
        (true, Some(6)) => {
            "Your voice is not being recorded, because Dingo may not use the microphone. Allow it in System Settings, under Privacy & Security > Microphone. Then start a new recording."
        }
        (true, Some(7)) => {
            "No microphone is connected, so your voice is not being recorded. Connect one, then start a new recording."
        }
        (true, _) => {
            "Your voice is not being recorded, because the microphone stopped. Check that it is connected, then start a new recording."
        }
        (false, Some(6)) if !windows => {
            "The other side is not being recorded, because Dingo may not record the sound of this computer. Allow it in System Settings, under Privacy & Security > Screen & System Audio Recording. Then start a new recording."
        }
        (false, _) => {
            "The other side is not being recorded, because Dingo gets no sound from this computer. Check your speakers or headset, then start a new recording."
        }
    }
}

fn recognition_warning(is_mic: bool) -> &'static str {
    if is_mic {
        "Your voice is not being written down any more, because speech recognition stopped. Start a new recording."
    } else {
        "The other side is not being written down any more, because speech recognition stopped. Start a new recording."
    }
}

/// A recorder can run and deliver only silence. Say so while there is time to fix it.
fn silent_mic_warning(waits: bool, elapsed: Duration) -> Option<&'static str> {
    (waits && elapsed > Duration::from_secs(10)).then_some(
        "No sound from your microphone yet. Check that it is not muted and that your computer uses the right one.",
    )
}

/// macOS answers a recorder without permission with silence instead of an error. The other side
/// can also just be quiet, so this waits longer.
fn silent_system_warning(waits: bool, elapsed: Duration) -> Option<&'static str> {
    (waits && elapsed > Duration::from_secs(60)).then_some(
        "No sound from the other side yet. If they are speaking, allow System Audio Recording for Dingo in System Settings > Privacy & Security.",
    )
}

pub(super) fn status(data_dir: &Path, query: &str) -> String {
    // Every page asks this when it opens. Without a recording it must not touch the folder of the
    // meetings: macOS would ask everybody for access to it, also those who never record.
    if query_param(query, "if").as_deref() == Some("recording") && !recording() {
        return r#"{"active":null}"#.to_owned();
    }
    let search_q = query_param(query, "q");
    let cfg = load_config(data_dir);
    // Each check starts a program, and the page asks every second during a meeting. Then both
    // run already, and a slow computer needs its time for them.
    let recording = recording();
    let capture_ok = recording || helper_ok("meeting-capture");
    let asr_ok = recording || helper_ok("dictation-tinyasr");
    let mut missing = Vec::new();
    if !capture_ok {
        missing.push("meeting-capture");
    }
    if !asr_ok {
        missing.push("dictation-tinyasr");
    }

    // Why recording cannot start, for the message on the page.
    let blocked_by = if !SUPPORTED {
        Some("platform")
    } else if helper_path("meeting-capture").is_none() || helper_path("dictation-tinyasr").is_none()
    {
        Some("app")
    } else if !asr_ok {
        Some("language")
    } else if cfg!(windows) && !capture_ok {
        Some("device")
    } else {
        None
    };

    let installed_languages: Vec<serde_json::Value> = voice_packs::installed_stt_languages()
        .into_iter()
        .map(|(code, label)| serde_json::json!({"code": code, "label": label}))
        .collect();

    let guard = lock();
    let active_json = guard.active.as_ref().map(|a| {
        let start_idx = a.entries.len().saturating_sub(MAX_LIVE_ENTRIES);
        let entries: Vec<serde_json::Value> = a.entries[start_idx..]
            .iter()
            .map(|e| {
                serde_json::json!({
                    "channel": a.name_of(&e.label),
                    "timestamp": e.timestamp,
                    "text": e.text,
                })
            })
            .collect();
        let elapsed = a.started_at.elapsed().as_secs_f64();
        let visible_partial_mic =
            if is_partial_mic_echo(elapsed, &a.mic.partial, &a.system.partial, &a.entries) {
                ""
            } else {
                a.mic.partial.as_str()
            };
        serde_json::json!({
            "id": a.id,
            "title": a.title,
            "lang": a.lang,
            "file_name": a.file_path.file_name().map(|n| n.to_string_lossy().into_owned()),
            "file_path": a.file_path.display().to_string(),
            "elapsed_secs": elapsed as u64,
            "silent_secs": a.last_speech_at.elapsed().as_secs(),
            "mic_level": a.mic.level,
            "sys_level": a.system.level,
            "warnings": a.warnings(),
            "partial_mic": visible_partial_mic,
            "partial_system": a.system.partial,
            "entries": entries,
        })
    });

    serde_json::json!({
        "available": capture_ok && asr_ok,
        "missing": missing,
        "blocked_by": blocked_by,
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

/// `fs::canonicalize` answers `\\?\C:\Users` on Windows. Explorer does not open that, and it
/// is not what a person would call the folder.
pub(crate) fn plain_path(path: PathBuf) -> PathBuf {
    let Some(rest) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) else {
        return path;
    };
    match rest.strip_prefix(r"UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        None => path,
    }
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
    Ok((plain_path(base), plain_path(resolved)))
}

impl MeetingState {
    /// The recording that writes to `resolved`, from `resolve_meeting_file`.
    fn recording_to(&mut self, resolved: &Path) -> Option<&mut ActiveSession> {
        self.active
            .as_mut()
            .filter(|active| is_same_file(&active.file_path, resolved))
    }
}

fn lock() -> MutexGuard<'static, MeetingState> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

fn is_same_file(path: &Path, resolved: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|path| plain_path(path) == resolved)
}

/// The meeting `name`. With `for`, the answer is what an agent gets, see `attach`. `for` is the
/// session it goes to, `draft` for a message that starts one, or the `draft` of an earlier answer
/// for the same message.
pub(super) fn read_file(data_dir: &Path, query: &str) -> (u16, String) {
    let Some(name) = query_param(query, "name") else {
        return (400, json_error("Missing transcript file name"));
    };
    let cfg = load_config(data_dir);
    let (_, resolved) = match resolve_meeting_file(&cfg.output_dir, &name) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    if let Some(chat) = query_param(query, "for") {
        if super::is_for_private_draft(query) {
            return (409, json_error(ATTACHMENTS_REFUSED));
        }
        let used = query_param(query, "used").and_then(|bytes| bytes.parse().ok());
        return for_agent(data_dir, &resolved, &chat, used.unwrap_or(0));
    }
    let Ok(meta) = fs::metadata(&resolved) else {
        return (404, json_error("Transcript file not found"));
    };
    if meta.len() > MAX_READ_BYTES {
        return (413, json_error("Transcript file is too large to preview"));
    }
    let Ok(content) = fs::read_to_string(&resolved) else {
        return (500, json_error("Cannot read transcript file"));
    };
    (200, meeting_json(&resolved, &content))
}

fn for_agent(data_dir: &Path, path: &Path, chat: &str, used: usize) -> (u16, String) {
    let store = match crate::open_store(data_dir) {
        Ok(store) => store,
        Err(err) => return (500, json_error(&err)),
    };
    let draft = if chat == "draft" {
        Some(uuid::Uuid::new_v4().to_string())
    } else if dingo_core::draft_parts::is_draft(&store, chat) {
        Some(chat.to_owned())
    } else if let Ok(Some(run)) = store.get_run(chat) {
        if is_private(data_dir, &run.project_root) {
            return (409, json_error(ATTACHMENTS_REFUSED));
        }
        None
    } else {
        return (400, json_error("This session is not there any more"));
    };
    let chat = draft.as_deref().unwrap_or(chat);
    let Ok(content) = fs::read_to_string(path) else {
        return (500, json_error("Cannot read transcript file"));
    };
    match attach::meeting(data_dir, chat, &content, used) {
        Ok(made) => {
            let title = heading(content.lines().next().unwrap_or_default());
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let body = serde_json::json!({
                "name": name,
                "title": title.unwrap_or(&name),
                "content": made.text,
                "parts": made.parts,
                "draft": draft.filter(|_| made.parts > 0),
            });
            (200, body.to_string())
        }
        Err(e) => (
            500,
            json_error(&format!("Cannot prepare the meeting for the agent: {e}")),
        ),
    }
}

/// Windows PowerShell comes with every Windows and can show the folder dialog. The invisible owner
/// is on top because a window of a background program opens behind Dingo otherwise. The answer
/// goes out as UTF-8 bytes: the code page of the console would lose letters such as `ş`.
#[cfg(windows)]
const PICK_FOLDER: &str = "$ErrorActionPreference = 'Stop'; \
Add-Type -AssemblyName System.Windows.Forms; \
$dialog = New-Object System.Windows.Forms.FolderBrowserDialog; \
$dialog.Description = $env:DINGO_FOLDER_PROMPT; \
$dialog.SelectedPath = $env:DINGO_FOLDER; \
$owner = New-Object System.Windows.Forms.Form -Property @{ TopMost = $true }; \
if ($dialog.ShowDialog($owner) -eq 'OK') { \
$bytes = [Text.Encoding]::UTF8.GetBytes($dialog.SelectedPath); \
[Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length) }";

#[cfg(windows)]
fn powershell(script: &str) -> Command {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut command =
        Command::new(Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    command.args(["-NoProfile", "-STA", "-Command", script]);
    command
}

#[cfg(windows)]
fn folder_dialog(prompt: &str, current: &Path) -> Command {
    let mut command = powershell(PICK_FOLDER);
    command.env("DINGO_FOLDER_PROMPT", prompt);
    command.env("DINGO_FOLDER", current);
    command
}

#[cfg(not(windows))]
fn folder_dialog(prompt: &str, current: &Path) -> Command {
    // The texts are arguments, so nothing in a folder name can become part of the script.
    const PICK_FOLDER: &str = "on run {title, start}
activate
if start is \"\" then return POSIX path of (choose folder with prompt title)
return POSIX path of (choose folder with prompt title default location (POSIX file start))
end run";
    let mut command = Command::new("osascript");
    command.args(["-e", PICK_FOLDER, prompt]).arg(current);
    command
}

/// Lets the user choose a folder in the window of the system. `None` when they cancel.
fn choose_folder(prompt: &str, current: &Path) -> Result<Option<String>, (u16, String)> {
    if !SUPPORTED {
        return Err((
            501,
            json_error("Native folder picker is supported on macOS and Windows"),
        ));
    }
    let current = fs::canonicalize(current)
        .map(plain_path)
        .unwrap_or_default();
    let out = folder_dialog(prompt, &current)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| (500, json_error(&format!("Cannot open folder picker: {e}"))))?;
    if !out.status.success() {
        // `osascript` fails when the user cancels, PowerShell only when there was no dialog.
        if cfg!(windows) {
            return Err((500, json_error("Cannot open folder picker")));
        }
        return Ok(None);
    }
    let chosen = String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches('/')
        .to_owned();
    Ok(Some(chosen).filter(|path| !path.is_empty()))
}

/// The folder for a new session.
pub(super) fn pick_project(body: &str) -> (u16, String) {
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let current = Path::new(parsed["current"].as_str().unwrap_or_default());
    match choose_folder("Choose a project folder", current) {
        Ok(path) => (200, serde_json::json!({ "path": path }).to_string()),
        Err(error) => error,
    }
}

pub(super) fn pick_folder(data_dir: &Path) -> (u16, String) {
    let mut cfg = load_config(data_dir);
    let chosen = match choose_folder("Choose Meetings folder", &cfg.output_dir) {
        Ok(Some(path)) => path,
        Ok(None) => return (200, serde_json::json!({"cancelled": true}).to_string()),
        Err(error) => return error,
    };
    cfg.output_dir = PathBuf::from(&chosen);
    if let Err(err) = save_config(data_dir, &cfg) {
        return (500, json_error(&err));
    }
    (200, status(data_dir, ""))
}

/// Explorer reads its command line itself and wants the quotes around the path only.
#[cfg(any(windows, test))]
fn explorer_select(file: &Path) -> String {
    format!("/select,\"{}\"", file.display())
}

/// Opens the folder in Finder or Explorer, with `path` selected when it is a file.
fn reveal_command(path: &Path, is_file: bool) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("explorer");
        if is_file {
            command.raw_arg(explorer_select(path));
        } else {
            command.arg(path);
        }
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("open");
        if is_file {
            command.arg("-R");
        }
        command.arg(path);
        command
    }
}

/// Opens the folder of `path` with the file selected.
pub(super) fn show_file(path: &Path) -> Result<(), String> {
    if !SUPPORTED {
        return Err("Showing the folder is supported on macOS and Windows".into());
    }
    reveal_command(&plain_path(path.to_owned()), true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

pub(super) fn reveal(data_dir: &Path, body: &str) -> (u16, String) {
    if !SUPPORTED {
        return (
            501,
            json_error("Showing the folder is supported on macOS and Windows"),
        );
    }
    let cfg = load_config(data_dir);
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let (path, is_file) = if let Some(name) = parsed["name"].as_str().filter(|s| !s.is_empty()) {
        match resolve_meeting_file(&cfg.output_dir, name) {
            Ok((_, resolved)) => (resolved, true),
            Err(err) => return err,
        }
    } else {
        let _ = fs::create_dir_all(&cfg.output_dir);
        let folder = fs::canonicalize(&cfg.output_dir).map(plain_path);
        (folder.unwrap_or(cfg.output_dir), false)
    };
    let _ = reveal_command(&path, is_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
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
    // Preserve timestamp prefix (`YYYY-MM-DD_HH-MM-SS_` or `meeting-..._`) when updating slug.
    let prefix = name.rfind('_').map(|i| &name[..=i]).unwrap_or("");
    let candidate = base.join(format!("{prefix}{}.md", slugify(new_title)));
    let path = if candidate.exists() {
        resolved.clone()
    } else {
        candidate
    };

    // The lock is held to the end, so that no recording starts or stops in between.
    let mut meetings = lock();
    let (saved, content) = if let Some(active) = meetings.recording_to(&resolved) {
        (active.rename(new_title, path.clone()), active.text())
    } else {
        let Ok(content) = fs::read_to_string(&resolved) else {
            return (500, json_error("Cannot read transcript file"));
        };
        let content = with_title(&content, new_title);
        let saved = replace_file(&path, &content);
        if saved.is_ok() && path != resolved {
            let _ = fs::remove_file(&resolved);
        }
        (saved, content)
    };
    match saved {
        Ok(()) => (200, meeting_json(&path, &content)),
        Err(e) => (
            500,
            json_error(&format!("Cannot save renamed meeting: {e}")),
        ),
    }
}

fn with_title(content: &str, title: &str) -> String {
    let (first, rest) = content.split_once('\n').unwrap_or((content, ""));
    if first.trim_start().starts_with("# ") {
        format!("# {title}\n{rest}")
    } else {
        format!("# {title}\n\n{content}")
    }
}

/// A meeting as the page reads it.
fn meeting_json(path: &Path, content: &str) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let title = heading(content.lines().next().unwrap_or_default());
    serde_json::json!({
        "ok": true,
        "name": name,
        "title": title.unwrap_or_else(|| name.trim_end_matches(".md")),
        "path": path.display().to_string(),
        "content": content,
    })
    .to_string()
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
    if lock().recording_to(&resolved).is_some() {
        return (
            409,
            json_error("Stop recording before deleting this meeting"),
        );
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
    let mut meetings = lock();
    let (saved, content) = if let Some(active) = meetings.recording_to(&resolved) {
        (active.rename_speaker(from, to), active.text())
    } else {
        let Ok(content) = fs::read_to_string(&resolved) else {
            return (500, json_error("Cannot read transcript file"));
        };
        let content = with_speaker(&content, from, to);
        (replace_file(&resolved, &content), content)
    };
    match saved {
        Ok(()) => (200, meeting_json(&resolved, &content)),
        Err(e) => (500, json_error(&format!("Cannot save transcript: {e}"))),
    }
}

fn with_speaker(content: &str, from: &str, to: &str) -> String {
    let (old, new) = (format!("] {from}:**"), format!("] {to}:**"));
    let rename = |line: &str| {
        if line.starts_with("- **[") {
            line.replacen(&old, &new, 1)
        } else {
            line.to_owned()
        }
    };
    content.split_inclusive('\n').map(rename).collect()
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
    match lock().active.as_mut() {
        Some(active) => active.add_note(single_line),
        None => return (409, json_error("No active recording")),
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
    if !SUPPORTED {
        return (
            501,
            json_error("Meetings can be recorded on macOS and Windows only"),
        );
    }
    let Some(capture_bin) = helper_path("meeting-capture") else {
        return (503, json_error("Meeting capture helper is unavailable"));
    };
    if helper_path("dictation-tinyasr").is_none() {
        return (
            503,
            json_error("Install a speech language in Settings → Voice first"),
        );
    }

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

    // Held until both sides run: a second start waits for its answer, and so do the first words.
    let mut meetings = lock();
    if meetings.active.is_some() {
        return (409, json_error("A meeting recording is already active"));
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
    let _ = output_file.write_all(header(&title, &human_date).as_bytes());
    let _ = output_file.flush();

    let extra_keywords = parsed["keywords"]
        .as_str()
        .map(voice_packs::parse_custom_words)
        .unwrap_or_default();
    let keywords_env = voice_packs::keywords_env_value(&extra_keywords);

    let [mic, system] = [true, false].map(|is_mic| {
        let programs = channel_programs(&capture_bin, is_mic, &cfg.lang, keywords_env.as_deref());
        start_channel(programs, is_mic, &id, state().clone())
    });
    if mic.capture.is_none() && system.capture.is_none() {
        drop(output_file);
        let _ = fs::remove_file(&file_path);
        return (
            500,
            json_error("The recording did not start. Restart Dingo, then try again."),
        );
    }

    let now = Instant::now();
    meetings.last_error = None;
    meetings.active = Some(ActiveSession {
        id: id.clone(),
        title,
        lang: cfg.lang,
        recorded_on: human_date,
        names: HashMap::new(),
        file_path,
        started_at: now,
        last_speech_at: now,
        mic,
        system,
        stopping: false,
        told: Vec::new(),
        entries: Vec::new(),
        output_file: Some(output_file),
    });
    drop(meetings);
    watch(data_dir.to_owned(), id);
    (200, status(data_dir, ""))
}

/// Asks a recorder to end, so that the last words still reach the transcript.
fn stop_child(child: &mut Child) {
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // Windows has no such signal. Its recorder ends when stdin closes, after it passed on what
    // speech recognition has not read yet, which takes longer on a slow computer.
    #[cfg(not(unix))]
    drop(child.stdin.take());
    let tries = if cfg!(windows) { 100 } else { 20 };
    for _ in 0..tries {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) fn stop(data_dir: &Path) -> (u16, String) {
    // Take capture children + reader handles FIRST while keeping `active` alive in state,
    // so final `commit` events flushed by `dictation-tinyasr --stream` on EOF still write to the file!
    let sides = {
        let mut guard = lock();
        let Some(active) = guard.active.as_mut() else {
            return (200, status(data_dir, ""));
        };
        active.stopping = true;
        [&mut active.mic, &mut active.system]
            .map(|channel| (channel.capture.take(), channel.reader.take()))
    };
    let (captures, readers): (Vec<_>, Vec<_>) = sides.into_iter().unzip();
    for mut capture in captures.into_iter().flatten() {
        stop_child(&mut capture);
    }
    for reader in readers.into_iter().flatten() {
        let _ = reader.join();
    }
    {
        let mut guard = lock();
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

    /// A meeting that is being recorded to `path`, without a recorder.
    fn session_in(path: &Path, title: &str) -> ActiveSession {
        let recorded_on = "28 Dec 2026 · 10:00".to_owned();
        fs::write(path, header(title, &recorded_on)).unwrap();
        ActiveSession {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            lang: "tr".into(),
            recorded_on,
            names: HashMap::new(),
            file_path: path.to_owned(),
            started_at: Instant::now(),
            last_speech_at: Instant::now(),
            mic: Channel::default(),
            system: Channel::default(),
            stopping: false,
            told: Vec::new(),
            entries: Vec::new(),
            output_file: OpenOptions::new().append(true).open(path).ok(),
        }
    }

    /// The recording of this process while a test runs. There is only one.
    struct Recording {
        data_dir: PathBuf,
        _alone: std::sync::MutexGuard<'static, ()>,
    }

    impl Recording {
        fn of(title: &str) -> Self {
            static ALONE: Mutex<()> = Mutex::new(());
            let alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
            let id = uuid::Uuid::new_v4();
            let data_dir = std::env::temp_dir().join(format!("dingo-meetings-live-{id}"));
            let output_dir = data_dir.join("out");
            fs::create_dir_all(&output_dir).unwrap();
            let lang = "tr".to_owned();
            let cfg = MeetingConfig {
                output_dir: output_dir.clone(),
                lang,
                bot_id: None,
            };
            save_config(&data_dir, &cfg).unwrap();
            let path = output_dir.join(format!("2026-12-28_10-00-00_{}.md", slugify(title)));
            lock().active = Some(session_in(&path, title));
            Self {
                data_dir,
                _alone: alone,
            }
        }

        fn says(&self, is_mic: bool, label: &str, secs: f64, text: &str) {
            let mut guard = lock();
            let active = guard.active.as_mut().unwrap();
            active.record_commit(is_mic, label, secs, text);
        }

        fn status(&self) -> serde_json::Value {
            serde_json::from_str(&status(&self.data_dir, "")).unwrap()
        }

        /// Sends `body` with the name of the file that is being recorded.
        fn ask(
            &self,
            what: fn(&Path, &str) -> (u16, String),
            mut body: serde_json::Value,
        ) -> serde_json::Value {
            body["name"] = self.status()["active"]["file_name"].clone();
            let (code, answer) = what(&self.data_dir, &body.to_string());
            assert_eq!(code, 200, "{answer}");
            serde_json::from_str(&answer).unwrap()
        }

        /// Ends the recording and returns the only file it left.
        fn stop(&self) -> String {
            assert_eq!(stop(&self.data_dir).0, 200);
            let files: Vec<_> = fs::read_dir(self.data_dir.join("out"))
                .unwrap()
                .map(|file| file.unwrap().path())
                .collect();
            assert_eq!(files.len(), 1, "{files:?}");
            fs::read_to_string(&files[0]).unwrap()
        }
    }

    impl Drop for Recording {
        fn drop(&mut self) {
            state().lock().unwrap_or_else(|e| e.into_inner()).active = None;
            let _ = fs::remove_dir_all(&self.data_dir);
        }
    }

    #[test]
    fn a_name_given_during_the_recording_is_for_old_and_new_lines() {
        for label in ["Others", "Speaker 1"] {
            let recording = Recording::of("Sync");
            recording.says(false, label, 1.0, "Bütçeyi konuşalım.");
            recording.says(false, "Speaker 2", 3.0, "Olur.");
            let doc = recording.ask(
                rename_speaker,
                serde_json::json!({"from": label, "to": "Ayşe"}),
            );
            assert!(doc["content"]
                .as_str()
                .unwrap()
                .contains("] Ayşe:** Bütçeyi"));
            recording.says(false, label, 6.0, "Cuma günü sunum var.");
            // The microphone hears the speakers. Taking that line out writes the file again.
            recording.says(true, "You", 9.0, "Raporu yarın sabah gönderiyorum size.");
            recording.says(false, label, 9.4, "Raporu yarın sabah gönderiyorum size.");
            // A second thought is about all the lines too.
            recording.ask(
                rename_speaker,
                serde_json::json!({"from": "Ayşe", "to": "Ayşe K."}),
            );
            recording.says(false, label, 14.0, "Görüşürüz.");
            let live = recording.status()["active"]["entries"].to_string();
            let text = recording.stop();
            for line in ["Bütçeyi", "Cuma", "Raporu", "Görüşürüz"] {
                assert!(text.contains(&format!("] Ayşe K.:** {line}")), "{text}");
                assert!(live.contains(line), "{live}");
            }
            assert_eq!(live.matches("Ayşe K.").count(), 4, "{live}");
            assert!(text.contains("] Speaker 2:** Olur."), "{text}");
            assert_eq!(text.lines().filter(|l| l.starts_with("- **")).count(), 5);
        }
    }

    #[test]
    fn a_name_can_be_shared_and_changed_for_everybody_who_has_it() {
        let recording = Recording::of("Sync");
        recording.says(false, "Speaker 1", 1.0, "Merhaba.");
        for (from, to) in [("Speaker 1", "Speaker 2"), ("Speaker 2", "Ali")] {
            recording.ask(rename_speaker, serde_json::json!({"from": from, "to": to}));
        }
        recording.says(false, "Speaker 1", 5.0, "Birinci.");
        recording.says(false, "Speaker 2", 9.0, "İkinci.");
        let text = recording.stop();
        assert_eq!(text.matches("] Ali:**").count(), 3, "{text}");
    }

    #[test]
    fn a_title_and_a_note_during_the_recording_lose_no_line() {
        let recording = Recording::of("Sync");
        recording.says(false, "Others", 1.0, "Önce bu.");
        let doc = recording.ask(
            rename_meeting,
            serde_json::json!({"title": "Bütçe toplantısı"}),
        );
        assert_eq!(doc["title"], "Bütçe toplantısı");
        let live = recording.status()["active"].clone();
        assert_eq!(live["title"], "Bütçe toplantısı");
        assert_eq!(live["file_name"], doc["name"]);
        recording.says(false, "Others", 5.0, "Sonra bu.");
        let (code, _) = add_bookmark(&recording.data_dir, r#"{"text":"Buraya dön"}"#);
        assert_eq!(code, 200);
        recording.ask(
            rename_speaker,
            serde_json::json!({"from": "Others", "to": "Can"}),
        );
        recording.says(false, "Others", 9.0, "En son bu.");
        let text = recording.stop();
        assert!(
            text.starts_with("# Bütçe toplantısı\n\n*28 Dec 2026"),
            "{text}"
        );
        for line in [
            "] Can:** Önce",
            "] Can:** Sonra",
            "] Note:** Buraya",
            "] Can:** En son",
        ] {
            assert!(text.contains(line), "{line} is missing: {text}");
        }
    }

    /// Both programs of a side as shell scripts.
    #[cfg(unix)]
    fn programs(capture: &str, recognition: &str) -> Option<(Command, Command)> {
        let script = |text: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", text]);
            command
        };
        Some((script(capture), script(recognition)))
    }

    /// Speech recognition that writes one line and then listens until the sound ends.
    #[cfg(unix)]
    const LISTENS: &str =
        r#"echo '{"type":"commit","start":1,"text":"Merhaba herkese."}'; cat > /dev/null"#;

    #[cfg(unix)]
    impl Recording {
        fn start(&self, is_mic: bool, programs: Option<(Command, Command)>) {
            let id = lock().active.as_ref().unwrap().id.clone();
            let channel = start_channel(programs, is_mic, &id, state().clone());
            *lock().active.as_mut().unwrap().channel(is_mic) = channel;
        }

        /// What the user is told until `enough`, at most for five seconds.
        fn news(&self, enough: usize) -> Vec<&'static str> {
            let mut news = Vec::new();
            for _ in 0..100 {
                news.extend(lock().active.as_mut().unwrap().news());
                if news.len() >= enough {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            news
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_side_that_ends_is_told_once_and_the_other_goes_on() {
        let missing = || {
            let nowhere = || Command::new("/no/such/program");
            Some((nowhere(), nowhere()))
        };
        let lost = capture_warning(false, None, cfg!(windows));
        let denied = capture_warning(false, Some(6), cfg!(windows));
        let deaf = recognition_warning(false);
        for (what, system, expected) in [
            ("it cannot start", missing(), lost),
            (
                "no speech recognition",
                programs("sleep 60", "exit 3"),
                deaf,
            ),
            (
                "recognition stops",
                programs("sleep 60", "kill -9 $$"),
                deaf,
            ),
            (
                "the recorder ends with 0",
                programs("exit 0", LISTENS),
                lost,
            ),
            ("the recorder fails", programs("exit 5", LISTENS), lost),
            ("the system denies it", programs("exit 6", LISTENS), denied),
        ] {
            let recording = Recording::of("Sync");
            recording.start(true, programs("exec sleep 60", LISTENS));
            recording.start(false, system);
            assert_eq!(recording.news(1), [expected], "{what}");
            assert!(lock().active.as_mut().unwrap().news().is_empty(), "{what}");
            let active = recording.status()["active"].clone();
            assert_eq!(active["warnings"], serde_json::json!([expected]), "{what}");
            recording.says(true, "You", 30.0, "Ben devam ediyorum.");
            assert!(recording.stop().contains("] You:** Ben devam"), "{what}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn both_sides_can_end_and_a_stop_is_no_fault() {
        let recording = Recording::of("Sync");
        recording.start(true, programs("exit 7", LISTENS));
        recording.start(false, programs("exit 0", LISTENS));
        let news = recording.news(2);
        assert!(news.contains(&capture_warning(true, Some(7), false)));
        assert!(news.contains(&capture_warning(false, Some(0), false)));
        drop(recording);

        let recording = Recording::of("Sync");
        for is_mic in [true, false] {
            recording.start(is_mic, programs("exec sleep 60", LISTENS));
        }
        assert!(lock().active.as_mut().unwrap().news().is_empty());
        let mut active = lock();
        let active = active.active.as_mut().unwrap();
        active.stopping = true;
        for channel in [&mut active.mic, &mut active.system] {
            stop_child(channel.capture.as_mut().unwrap());
        }
        thread::sleep(Duration::from_millis(200));
        assert!(active.news().is_empty());
    }

    #[test]
    fn every_warning_names_the_side_and_the_next_step() {
        for is_mic in [true, false] {
            let side = if is_mic {
                "our voice"
            } else {
                "The other side"
            };
            let mut warnings = vec![recognition_warning(is_mic)];
            for code in [None, Some(0), Some(5), Some(6), Some(7)] {
                warnings.extend([true, false].map(|win| capture_warning(is_mic, code, win)));
            }
            for warning in warnings {
                assert!(warning.contains(side), "{warning}");
                assert!(warning.ends_with("tart a new recording."), "{warning}");
            }
        }
    }

    #[test]
    fn a_page_that_opens_does_not_touch_the_folder_without_a_recording() {
        let recording = Recording::of("Sync");
        let ask = || -> serde_json::Value {
            serde_json::from_str(&status(&recording.data_dir, "if=recording")).unwrap()
        };
        assert_eq!(ask()["active"]["title"], "Sync");
        recording.stop();
        assert_eq!(ask(), serde_json::json!({"active": null}));
    }

    #[test]
    fn a_name_that_cannot_be_saved_is_not_shown_either() {
        let recording = Recording::of("Sync");
        recording.says(false, "Others", 1.0, "Merhaba.");
        let file = PathBuf::from(recording.status()["active"]["file_path"].as_str().unwrap());
        fs::create_dir(file.with_extension("md.tmp")).unwrap();
        let name = file.file_name().unwrap().to_str().unwrap();
        let body = serde_json::json!({"name": name, "from": "Others", "to": "Can"});
        assert_eq!(
            rename_speaker(&recording.data_dir, &body.to_string()).0,
            500
        );
        assert_eq!(
            recording.status()["active"]["entries"][0]["channel"],
            "Others"
        );
        recording.says(false, "Others", 5.0, "Devam.");
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("] Others:**").count(), 2, "{text}");
    }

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
    fn dates_have_the_same_shape_on_every_system() {
        assert_eq!(
            date_labels((2026, 12, 4), (9, 5, 7)),
            (
                "2026-12-04_09-05-07".to_owned(),
                "04 Dec 2026 · 09:05".to_owned(),
                "04 Dec 09:05".to_owned()
            )
        );
        let (prefix, long, short) = local_date_labels();
        assert_eq!(
            (prefix.len(), long.chars().count(), short.len()),
            (19, 19, 12)
        );
    }

    #[test]
    fn paths_are_the_ones_a_person_and_explorer_know() {
        for (from, to) in [
            (r"\\?\C:\Users\Ayşe\Meetings", r"C:\Users\Ayşe\Meetings"),
            (r"\\?\UNC\server\team\Meetings", r"\\server\team\Meetings"),
            (r"\\?\Volume{1}\Meetings", r"\\?\Volume{1}\Meetings"),
            ("/Users/ayse/Meetings", "/Users/ayse/Meetings"),
        ] {
            assert_eq!(plain_path(PathBuf::from(from)), PathBuf::from(to));
        }
        assert_eq!(
            explorer_select(Path::new(r"C:\My Meetings\a.md")),
            r#"/select,"C:\My Meetings\a.md""#
        );
    }

    #[test]
    fn a_meeting_being_recorded_is_found_by_its_full_path() {
        let tmp =
            std::env::temp_dir().join(format!("dingo-meetings-active-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("now.md"), "# Now\n").unwrap();
        // The folder in the settings is rarely the path that the system answers.
        let output_dir = tmp.join("sub").join("..");
        let (_, resolved) = resolve_meeting_file(&output_dir, "now.md").unwrap();
        assert!(is_same_file(&output_dir.join("now.md"), &resolved));
        assert!(!is_same_file(&output_dir.join("other.md"), &resolved));
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn warnings_name_the_settings_of_the_system() {
        for mic in [true, false] {
            for code in [None, Some(5), Some(6)] {
                assert!(!capture_warning(mic, code, true).contains("System Settings"));
            }
            assert!(capture_warning(mic, Some(6), false).contains("System Settings"));
        }
        assert!(capture_warning(true, Some(6), true).contains("Privacy & security > Microphone"));
        assert!(!capture_warning(true, Some(5), true).contains("Privacy"));
    }

    /// `sort` prints when its input ends, as the recorder passes on the last words.
    #[cfg(windows)]
    #[test]
    fn stopping_lets_the_recorder_finish() {
        use std::io::Read;
        let system = std::env::var_os("SystemRoot").unwrap();
        let mut child = Command::new(Path::new(&system).join(r"System32\sort.exe"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "last words").unwrap();
        let mut stdout = child.stdout.take().unwrap();
        stop_child(&mut child);
        let mut text = String::new();
        stdout.read_to_string(&mut text).unwrap();
        assert_eq!(text.trim(), "last words");
    }

    /// Nobody can click a dialog in a test, but a typing mistake in the script shows here.
    #[cfg(windows)]
    #[test]
    fn the_folder_dialog_script_is_valid() {
        let output = powershell("$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.Windows.Forms; [void][ScriptBlock]::Create($env:SCRIPT); [void](New-Object System.Windows.Forms.Form -Property @{ TopMost = $true })")
            .env("SCRIPT", PICK_FOLDER)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_folder_dialog_script_is_valid() {
        let command = folder_dialog("Choose", Path::new("/a \" b"));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[2..], ["Choose", "/a \" b"]);
        let script = std::env::temp_dir().join(format!("dingo-pick-{}.scpt", std::process::id()));
        let output = Command::new("osacompile")
            .args(&args[..2])
            .arg("-o")
            .arg(&script)
            .output()
            .unwrap();
        let _ = fs::remove_file(&script);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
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

        // An agent gets all of it, also of a meeting that is too long for the page.
        let long = "# Long\n\n- **[00:01] Mic:** Hello\n".to_owned()
            + &"- **[00:02] Mic:** And so on.\n".repeat(90_000);
        fs::write(out.join("long.md"), &long).unwrap();
        assert_eq!(read_file(&tmp, "name=long.md").0, 413);
        for (name, parts) in [("demo", false), ("long", true)] {
            let (code, body) = read_file(&tmp, &format!("name={name}.md&for=draft&used=0"));
            let made: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!((code, made["parts"] != 0), (200, parts), "{name}");
        }
        assert_eq!(read_file(&tmp, "name=../secret.md&for=draft").0, 400);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_parts_for_a_new_session_wait_where_no_other_session_reads() {
        let tmp = std::env::temp_dir().join(format!("dingo-parts-{}", uuid::Uuid::new_v4()));
        let out = tmp.join("out");
        fs::create_dir_all(&out).unwrap();
        let cfg = MeetingConfig {
            output_dir: out.clone(),
            lang: "en".to_owned(),
            bot_id: None,
        };
        save_config(&tmp, &cfg).unwrap();
        let line = "- **[00:02] Mic:** And so on.\n";
        fs::write(
            out.join("long.md"),
            "# Long\n\n".to_owned() + &line.repeat(10_000),
        )
        .unwrap();
        let ask = |chat: &str| {
            let (code, body) = read_file(&tmp, &format!("name=long.md&for={chat}&used=0"));
            (
                code,
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            )
        };
        let attachments = tmp.join("attachments");

        let (code, first) = ask("draft");
        assert_eq!(code, 200);
        // Every agent may read the pictures in this one.
        assert!(!attachments.join("draft").exists());
        let id = first["draft"].as_str().expect("the ID of the draft");
        let folder = attachments.join(id);
        assert!(first["content"]
            .as_str()
            .unwrap()
            .contains(&folder.display().to_string()));
        assert_eq!(
            fs::read_dir(&folder).unwrap().count() as u64,
            first["parts"]
        );
        // A second meeting of the same message, and another message.
        assert_eq!(ask(id).1["draft"], id);
        assert_ne!(ask("draft").1["draft"], id);

        for chat in ["..%2F..%2Fout", "nobody", "", "%2Ftmp"] {
            assert_eq!(ask(chat).0, 400, "{chat}");
        }
        assert_eq!(fs::read_dir(&attachments).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_recorder_that_stays_silent_is_reported() {
        let seconds = Duration::from_secs;
        assert!(silent_mic_warning(true, seconds(11)).is_some());
        assert!(silent_mic_warning(true, seconds(3)).is_none());
        assert!(silent_mic_warning(false, seconds(60)).is_none());
        assert!(silent_system_warning(true, seconds(61)).is_some());
        assert!(silent_system_warning(true, seconds(30)).is_none());
        assert!(silent_system_warning(false, seconds(90)).is_none());
    }

    #[test]
    fn suppresses_speaker_bleed_in_both_orders_and_keeps_real_mic() {
        let tmp = std::env::temp_dir().join(format!("dingo-meetings-echo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("echo.md");
        let mut session = session_in(&path, "Echo Test");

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
        assert_eq!(session.entries[0].label, "Speaker 1");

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
        assert_eq!(session.entries[3].label, "Mic");
        assert_eq!(session.entries[4].label, "Mic");

        // Verify disk Markdown was rewritten cleanly with Speaker 1 / Speaker 2 labels and zero echoed Mic lines.
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("kucuk ana"));
        assert!(!disk.contains("Betta, Gama"));
        assert!(disk.contains("- **[00:00] Speaker 1:** Planlamayı"));
        assert!(disk.contains("- **[00:08] Speaker 2:** Alpha var."));
        assert!(disk.contains("sürüm tarihini haftaya mı alıyoruz?"));
        assert!(disk.contains("- **[00:20] Mic:** Tamam."));

        // When the file cannot be replaced, the new line is still added to it.
        fs::create_dir(path.with_extension("md.tmp")).unwrap();
        session.record_commit(true, "Mic", 40.0, "Bütçeyi cuma günü tekrar konuşalım.");
        session.record_commit(
            false,
            "Speaker 1",
            40.2,
            "Bütçeyi cuma günü tekrar konuşalım.",
        );
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("- **[00:40] Speaker 1:** Bütçeyi cuma"));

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
