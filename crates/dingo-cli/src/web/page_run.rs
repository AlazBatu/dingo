//! Runs an HTML file of a session in a browser of its own and shows it in the file preview.
//!
//! One request owns the browser: its answer carries the pictures, and the browser ends with it. So
//! a page of Dingo that is closed, reloaded or has crashed never leaves one behind. What the user
//! does in the picture comes in short requests of its own. Like every request, both need the
//! access key, which the page that runs here cannot have.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use dingo_core::browser::preview::{Input, Preview, Size};
use dingo_core::permissions::load_permission_policy;
use dingo_core::store::RunRecord;
use serde_json::{json, Value};

use super::browser::{connect, page_line, read_message, send_message};
use super::{json_error, query_param, respond_json};

/// A page nobody touches ends after this long.
const UNUSED: Duration = Duration::from_secs(10 * 60);
/// How often the browser is asked whether the page waits with a question. This also keeps it
/// alive: it ends itself when Dingo no longer asks.
const TICK: Duration = Duration::from_secs(1);
/// A question comes a moment after the click that leads to it.
const SETTLE: Duration = Duration::from_millis(150);
/// The first key can come before the empty page listens.
const OPEN_AGAIN: Duration = Duration::from_millis(300);
/// The program may answer its first command a moment before its stream is there.
const STREAM_TIMEOUT: Duration = Duration::from_secs(5);
/// Each is a Chrome of its own.
const MAX_PAGES: usize = 4;

struct Running {
    run_id: String,
    preview: Preview,
    /// Writes to the browser's stream. Closing it ends the page.
    browser: Mutex<TcpStream>,
    used: Mutex<Instant>,
    /// The view has left the empty page it starts with.
    is_open: AtomicBool,
    /// A new size of the view. Only [`keep`] sets it, once no question holds the page: a command
    /// in between would wait for the answer, and every other one behind it.
    size: Mutex<Option<Size>>,
    /// Asks for a look at the page before the next tick.
    look: SyncSender<()>,
    /// Why Dingo ended it, in the words of [`run`].
    ended: OnceLock<&'static str>,
}

impl Running {
    fn end(&self, why: &'static str) {
        let _ = self.ended.set(why);
        let _ = lock(&self.browser).shutdown(Shutdown::Both);
    }

    /// Ends a page that left a command unanswered: every later one would wait behind it.
    fn check<T>(&self, done: Result<T, String>) -> Result<T, String> {
        done.inspect_err(|err| {
            if Preview::is_stuck(err) {
                self.end("stuck");
            }
        })
    }

    fn take(&self, input: &Input) -> Result<(), String> {
        let done = match input {
            Input::Resize(size) => {
                *lock(&self.size) = Some(*size);
                return Ok(());
            }
            Input::Paste { text } => self.preview.paste(text),
            Input::Answer { accept, text } => self.preview.answer(*accept, text.as_deref()),
            other => {
                let message = other.message().unwrap_or_default();
                return send_message(&mut *lock(&self.browser), &message)
                    .map_err(|e| e.to_string());
            }
        };
        self.check(done)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn pages() -> MutexGuard<'static, HashMap<String, Arc<Running>>> {
    static PAGES: OnceLock<Mutex<HashMap<String, Arc<Running>>>> = OnceLock::new();
    lock(PAGES.get_or_init(Default::default))
}

fn size_of(query: &str) -> Option<Size> {
    let number = |name| query_param(query, name)?.parse().ok();
    Some(Size {
        width: number("width")?,
        height: number("height")?,
        scale: number("scale")?,
    })
}

fn start(
    data_dir: &Path,
    run: &RunRecord,
    file: &Path,
    folders: &[PathBuf],
    query: &str,
) -> Result<Preview, (u16, String)> {
    let size = size_of(query).ok_or((400, "missing size".to_owned()))?;
    if pages().len() >= MAX_PAGES {
        let many = "Too many pages run at the same time. Stop one of them first.";
        return Err((409, many.to_owned()));
    }
    let policy = load_permission_policy(&run.project_root, data_dir);
    Preview::start(data_dir, folders, file, policy, size).map_err(|err| (400, err))
}

/// Answers with one JSON object per line until the page is closed or its browser is gone. The
/// first names the page for [`input`]. The last one has a `state`: `unused`, `stuck` or `closed`.
pub(super) fn run(
    stream: &mut TcpStream,
    data_dir: &Path,
    run: &RunRecord,
    file: &Path,
    folders: &[PathBuf],
    query: &str,
) {
    let preview = match start(data_dir, run, file, folders, query) {
        Ok(preview) => preview,
        Err((status, err)) => return respond_json(stream, status, &json_error(&err)),
    };
    let connected = watch(&preview).and_then(|source| {
        let browser = source.get_ref().try_clone()?;
        Ok((source, browser.try_clone()?, browser, stream.try_clone()?))
    });
    let (mut source, hang_up, browser, mut from_page) = match connected {
        Ok(connected) => connected,
        Err(err) => {
            let why = format!("The page did not start. ({err})");
            return respond_json(stream, 500, &json_error(&why));
        }
    };
    let (look, looks) = sync_channel(1);
    let running = Arc::new(Running {
        run_id: run.id.clone(),
        preview,
        browser: Mutex::new(browser),
        used: Mutex::new(Instant::now()),
        is_open: AtomicBool::new(false),
        size: Mutex::default(),
        look,
        ended: OnceLock::new(),
    });
    let id = uuid::Uuid::new_v4().to_string();
    pages().insert(id.clone(), Arc::clone(&running));

    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let head = "HTTP/1.1 200 OK\r\n\
         Content-Type: application/x-ndjson\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n";
    let page = Arc::new(Mutex::new(stream));
    let mut is_there = lock(&page).write_all(head.as_bytes()).is_ok();
    is_there = is_there && say(&page, &json!({ "page": id }));
    thread::scope(|scope| {
        // The page has nothing more to say here, so the end of its side means that it is gone.
        scope.spawn(move || {
            let mut byte = [0u8; 1];
            loop {
                match from_page.read(&mut byte) {
                    Err(err) if is_wait(&err) => {}
                    Ok(1..) => {}
                    _ => break,
                }
            }
            let _ = hang_up.shutdown(Shutdown::Both);
        });
        let keeper = Arc::clone(&running);
        let told = Arc::clone(&page);
        scope.spawn(move || keep(&keeper, &looks, &told));

        while is_there {
            let line = match source.fill_buf() {
                Ok([]) => break,
                Ok(_) => match read_message(&mut source) {
                    Ok(Some(message)) => page_line(&message),
                    Ok(None) => None,
                    Err(_) => break,
                },
                Err(err) if is_wait(&err) => Some(String::new()),
                Err(_) => break,
            };
            if !running.is_open.load(Ordering::SeqCst) {
                let news: Value =
                    serde_json::from_str(line.as_deref().unwrap_or_default()).unwrap_or_default();
                let is_open = news["url"].as_str().is_some_and(|url| url != "about:blank");
                running.is_open.store(is_open, Ordering::SeqCst);
                // Until then the picture is empty.
                if news["image"].is_string() {
                    continue;
                }
            }
            if let Some(line) = line {
                is_there = write_line(&page, &line);
            }
        }
        running.end("closed");
        pages().remove(&id);
        say(&page, &json!({ "state": running.ended.get() }));
        // This also ends the first thread.
        let _ = lock(&page).shutdown(Shutdown::Both);
        let _ = running.look.try_send(());
    });
}

fn watch(preview: &Preview) -> std::io::Result<BufReader<TcpStream>> {
    let deadline = Instant::now() + STREAM_TIMEOUT;
    loop {
        let port = preview.stream_port();
        let source = port.map_or_else(|| Err(ErrorKind::NotFound.into()), connect);
        if source.is_ok() || Instant::now() > deadline {
            return source;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn is_wait(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn write_line(page: &Mutex<&mut TcpStream>, line: &str) -> bool {
    let mut page = lock(page);
    page.write_all(format!("{line}\n").as_bytes()).is_ok()
}

fn say(page: &Mutex<&mut TcpStream>, news: &Value) -> bool {
    write_line(page, &news.to_string())
}

/// Tells the user what the picture does not show, and ends a page that nobody uses.
fn keep(running: &Running, looks: &Receiver<()>, page: &Mutex<&mut TcpStream>) {
    let mut asked = None;
    while !running.is_open.load(Ordering::SeqCst) && running.ended.get().is_none() {
        let _ = send_message(&mut *lock(&running.browser), &Preview::open_message());
        thread::sleep(OPEN_AGAIN);
    }
    // Many pages ask at once.
    let _ = running.look.try_send(());
    loop {
        let woken = looks.recv_timeout(TICK);
        if running.ended.get().is_some() || woken == Err(RecvTimeoutError::Disconnected) {
            return;
        }
        if woken.is_ok() {
            thread::sleep(SETTLE);
        }
        if lock(&running.used).elapsed() > UNUSED {
            return running.end("unused");
        }
        match running.check(running.preview.dialog()) {
            // Whoever leaves a page of Dingo has decided that already.
            Ok(Some(dialog)) if dialog.kind == "beforeunload" => {
                let _ = running.preview.answer(true, None);
            }
            Ok(dialog) => {
                let size = lock(&running.size).take_if(|_| dialog.is_none());
                if let Some(size) = size {
                    let _ = running.check(running.preview.resize(size));
                }
                if dialog != asked {
                    say(page, &json!({ "dialog": dialog }));
                    asked = dialog;
                }
            }
            Err(_) => {}
        }
        let refused = running.preview.take_refused();
        if !refused.is_empty() {
            say(page, &json!({ "blocked": refused }));
        }
    }
}

/// What the user did in the picture of `page`, which has to be of this session.
pub(super) fn input(run_id: &str, page: &str, body: &str) -> (u16, String) {
    let running = pages()
        .get(page)
        .filter(|running| running.run_id == run_id)
        .cloned();
    let Some(running) = running else {
        return (404, json_error("This page no longer runs."));
    };
    let asked: Value = serde_json::from_str(body).unwrap_or_default();
    *lock(&running.used) = Instant::now();
    // The selected text goes to the clipboard of the user.
    let done = if asked["copy"] == true {
        let text = running.check(running.preview.selection());
        text.map(|text| json!({ "text": text }))
    } else {
        let Ok(inputs) = serde_json::from_value::<Vec<Input>>(asked["inputs"].clone()) else {
            return (400, json_error("unknown input"));
        };
        let taken = inputs.iter().try_for_each(|input| running.take(input));
        taken.map(|()| json!({ "ok": true }))
    };
    let _ = running.look.try_send(());
    match done {
        Ok(answer) => (200, answer.to_string()),
        Err(err) => (500, json_error(&err)),
    }
}
