//! Words while somebody still dictates. They are a preview: `dictation::transcribe` hears the
//! whole recording afterwards and has the last word.
//!
//! The page posts the sound in pieces. One `dictation-tinyasr --stream` per recording reads them,
//! and every answer holds the text so far. Sound and text stay in memory.
use super::{dictation, meetings, query_param, voice_packs, Command, Stdio, Write};
use std::io::{BufRead, BufReader};
use std::process::Child;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

struct Limits {
    /// The page sends a piece several times a second. Without one it is gone.
    idle: Duration,
    /// A recording ends after 30 seconds.
    whole: Duration,
}

const LIMITS: Limits = Limits {
    idle: Duration::from_secs(5),
    whole: Duration::from_secs(35),
};

#[derive(Default)]
struct Words {
    committed: String,
    partial: String,
    /// The helper has ended by itself, for example because no language is installed.
    over: bool,
}

impl Words {
    fn hear(&mut self, line: &str) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let text = event["text"].as_str().unwrap_or("").trim();
        match event["type"].as_str() {
            Some("partial") => self.partial = text.to_owned(),
            Some("commit") => {
                self.partial.clear();
                self.committed = join(&self.committed, text);
            }
            _ => {}
        }
    }
}

fn join(before: &str, after: &str) -> String {
    format!("{before} {after}").trim().to_owned()
}

/// A running helper. It ends when this is dropped.
struct Live {
    id: String,
    helper: Child,
    pieces: mpsc::Sender<Vec<u8>>,
    words: Arc<Mutex<Words>>,
    started: Instant,
    last_piece: Instant,
}

impl Live {
    fn start(id: &str, mut command: Command) -> Option<Self> {
        let mut helper = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let (mut sound, text) = helper.stdin.take().zip(helper.stdout.take())?;
        // The helper reads nothing while it loads the language, so a request must not wait for it.
        let (pieces, queue) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(
            move || {
                while queue.recv().is_ok_and(|p| sound.write_all(&p).is_ok()) {}
            },
        );
        let words = Arc::new(Mutex::new(Words::default()));
        let heard = Arc::clone(&words);
        std::thread::spawn(move || {
            for line in BufReader::new(text).lines().map_while(Result::ok) {
                lock(&heard).hear(&line);
            }
            lock(&heard).over = true;
        });
        Some(Self {
            id: id.to_owned(),
            helper,
            pieces,
            words,
            started: Instant::now(),
            last_piece: Instant::now(),
        })
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.helper.kill();
        let _ = self.helper.wait();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// At most one recording is heard at a time.
struct Slot(Mutex<Option<Live>>);

static SLOT: Slot = Slot(Mutex::new(None));

impl Slot {
    /// Begins a recording and ends the one before it.
    fn begin(&'static self, id: &str, command: Command, limits: Limits) {
        *lock(&self.0) = Live::start(id, command);
        let id = id.to_owned();
        std::thread::spawn(move || loop {
            std::thread::sleep(limits.idle / 20);
            let mut slot = lock(&self.0);
            let Some(live) = slot.as_ref().filter(|live| live.id == id) else {
                return;
            };
            if live.last_piece.elapsed() > limits.idle || live.started.elapsed() > limits.whole {
                *slot = None;
                return;
            }
        });
    }

    /// Passes the sound on and returns the text so far, or `None` when nobody listens.
    fn hear(&self, id: &str, sound: &[u8]) -> Option<String> {
        let mut slot = lock(&self.0);
        let live = slot.as_mut().filter(|live| live.id == id)?;
        live.last_piece = Instant::now();
        let _ = live.pieces.send(sound.to_vec());
        let words = lock(&live.words);
        let text = join(&words.committed, &words.partial);
        let over = words.over;
        drop(words);
        if over {
            *slot = None;
            return None;
        }
        Some(text)
    }

    fn end(&self, id: &str) {
        let mut slot = lock(&self.0);
        if slot.as_ref().is_some_and(|live| live.id == id) {
            *slot = None;
        }
    }
}

/// Answers `{"text": …}`, or `{"text": null}` when there are no live words and the page can stop
/// asking. `at` says whether this is the `first` piece, the `last` request, or one in between.
pub(super) fn piece(query: &str, sound: &[u8]) -> String {
    let id = query_param(query, "id").unwrap_or_default();
    let at = query_param(query, "at").unwrap_or_default();
    // A meeting needs the computer for its own two helpers, and nobody else can miss words there.
    if at == "last" || meetings::recording() {
        SLOT.end(&id);
        return serde_json::json!({ "text": null }).to_string();
    }
    if at == "first" {
        if let Some(command) = stream_command(query_param(query, "lang")) {
            SLOT.begin(&id, command, LIMITS);
        }
    }
    serde_json::json!({ "text": SLOT.hear(&id, sound) }).to_string()
}

fn stream_command(lang: Option<String>) -> Option<Command> {
    let mut command = dictation::helper_command("dictation-tinyasr")?;
    let lang = lang
        .filter(|code| voice_packs::is_known_stt_lang(code))
        .unwrap_or_else(voice_packs::detected_system_language);
    // The helper takes an installed language when this one is not.
    command.args(["--stream", "--lang", &lang]);
    if let Some(words) = voice_packs::keywords_env_value(&[]) {
        command.env("DINGO_VOICE_KEYWORDS", words);
    }
    Some(command)
}

#[test]
fn committed_words_stay_and_partial_words_change() {
    let mut words = Words::default();
    for line in [
        r#"{"type":"ready","lang":"tr"}"#,
        r#"{"type":"partial","text":"Merhaba dün"}"#,
        r#"{"type":"level","level":12}"#,
        r#"{"type":"commit","text":"Merhaba dünya."}"#,
        "not json",
        r#"{"type":"partial","text":"Nasıl"}"#,
        r#"{"type":"partial","text":"Nasılsın"}"#,
    ] {
        words.hear(line);
    }
    assert_eq!(
        join(&words.committed, &words.partial),
        "Merhaba dünya. Nasılsın"
    );
}

#[cfg(all(test, unix))]
mod process {
    use super::*;

    fn slot() -> &'static Slot {
        Box::leak(Box::new(Slot(Mutex::new(None))))
    }

    /// Says how many bytes it has heard, like the helper says words.
    fn counting_helper() -> Command {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            r#"n=0; while dd bs=4 count=1 2>/dev/null | grep -q .; do n=$((n+4)); echo "{\"type\":\"partial\",\"text\":\"$n\"}"; done"#,
        ]);
        command
    }

    /// Runs until it is killed, and does not even notice that its input is closed.
    fn deaf_helper() -> Command {
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        command
    }

    fn limits(idle: u64, whole: u64) -> Limits {
        Limits {
            idle: Duration::from_millis(idle),
            whole: Duration::from_millis(whole),
        }
    }

    fn pid(slot: &Slot) -> i32 {
        lock(&slot.0).as_ref().unwrap().helper.id() as i32
    }

    fn runs(pid: i32) -> bool {
        // SAFETY: signal 0 only asks whether the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn soon(done: impl Fn() -> bool) -> bool {
        (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            done()
        })
    }

    #[test]
    fn every_piece_reaches_the_helper_and_answers_the_text_so_far() {
        let slot = slot();
        slot.begin("a", counting_helper(), limits(5000, 5000));
        for _ in 0..3 {
            assert!(slot.hear("a", b"abcd").is_some());
        }
        assert!(soon(|| slot.hear("a", b"") == Some("12".to_owned())));
        assert_eq!(slot.hear("b", b"abcd"), None, "another recording");
    }

    #[test]
    fn the_helper_ends_with_the_recording() {
        let slot = slot();
        slot.begin("a", deaf_helper(), limits(5000, 5000));
        let first = pid(slot);
        slot.end("b");
        assert!(runs(first), "another recording cannot end it");
        slot.begin("b", deaf_helper(), limits(5000, 5000));
        assert!(!runs(first), "a new recording ends the one before");
        let second = pid(slot);
        slot.end("b");
        assert!(!runs(second));
        assert_eq!(slot.hear("b", b"abcd"), None, "a late piece starts nothing");
    }

    #[test]
    fn the_helper_ends_when_the_page_is_gone() {
        let slot = slot();
        slot.begin("a", deaf_helper(), limits(200, 60_000));
        let helper = pid(slot);
        assert!(soon(|| !runs(helper)));
    }

    #[test]
    fn the_helper_ends_when_the_recording_is_too_long() {
        let slot = slot();
        slot.begin("a", deaf_helper(), limits(2000, 300));
        let helper = pid(slot);
        assert!(soon(|| {
            slot.hear("a", b"abcd");
            !runs(helper)
        }));
    }

    #[test]
    fn a_helper_that_ends_by_itself_means_no_live_words() {
        let slot = slot();
        slot.begin("a", Command::new("/usr/bin/false"), limits(5000, 5000));
        assert!(soon(|| slot.hear("a", b"abcd").is_none()));
        assert!(lock(&slot.0).is_none());
    }
}
