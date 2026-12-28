//! Texts of a private session for the eyes of the user, with the real names. The database and the
//! daemon only have the masked ones, so whoever draws a screen or prints a line turns them back
//! last of all.
//!
//! # Why this does not lead to an agent
//!
//! - A [`View`] opens no vault in the daemon, in a thread that works for a run, or in a program that
//!   an agent has started, such as `dingo logs` in its shell. There the texts stay masked.
//! - It gives a [`Shown`], which the store, the chat, the inbox and an agent do not take:
//!
//! ```compile_fail,E0277
//! # fn f(view: dingo_core::private_view::View) {
//! let text: dingo_core::private_chat::UserText = view.text("Kişi_014").into();
//! # }
//! ```
//! ```compile_fail,E0308
//! # fn f(view: dingo_core::private_view::View, store: dingo_core::store::SqliteStore) {
//! let event = dingo_core::adapter::AgentEvent::TextDelta { text: String::new() };
//! store.append_event("run", 0, "alpha", &view.all(event));
//! # }
//! ```
//!
//!   [`Shown::on_screen`] is the only way to the text itself, and it says in its name what for.
//! - What the user copies from the screen and writes to the agent comes back through
//!   [`private_chat`](crate::private_chat), which masks it again.
//!
//! # How long names stay in memory
//!
//! Opening a vault asks the key store of the system. A program that shows sessions asks a lot more
//! often than the user looks, so an open vault stays for [`KEPT`] after its last use. It is read
//! again only when its file has changed. An ordinary session opens none.
//!
//! Numbers that were changed in the copy stay changed: only pseudonyms can be turned back in text.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use dingo_mask::chat::{unmask, Pieces};
use dingo_mask::Vault;
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};

use crate::adapter::AgentEvent;
use crate::private_workspace::{resolve, Error, PrivateWorkspaces, Turn, COPIES};
use crate::store::{RunRecord, StoredEvent};

/// How long an open vault stays after its last use.
pub const KEPT: Duration = Duration::from_secs(5 * 60);

/// Turns the texts of the session in one folder back.
#[derive(Clone)]
pub struct View {
    session: Option<Session>,
}

#[derive(Clone)]
struct Session {
    all: PrivateWorkspaces,
    /// Nothing when the folder leads to the copies and nobody can say to which.
    name: Option<String>,
    /// Or why the names stay hidden, without a name in it.
    vault: Result<Arc<Vault>, String>,
}

/// Something with real names in it, for the screen. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
#[must_use]
pub struct Shown<T>(T);

impl<T> Shown<T> {
    /// Only for what the user looks at. Never store it, log it or give it to an agent.
    pub fn on_screen(self) -> T {
        self.0
    }
}

impl<A> Shown<A> {
    /// Makes one thing for the screen out of three.
    pub(crate) fn from_parts<E, B, T>(
        first: Shown<A>,
        events: impl Iterator<Item = Shown<E>>,
        last: Shown<B>,
        make: impl FnOnce(A, Vec<E>, B) -> T,
    ) -> Shown<T> {
        Shown(make(first.0, events.map(|event| event.0).collect(), last.0))
    }
}

impl<T> fmt::Debug for Shown<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shown").finish_non_exhaustive()
    }
}

impl fmt::Debug for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("View")
            .field("is_private", &self.is_private())
            .finish_non_exhaustive()
    }
}

impl<T: Serialize> Serialize for Shown<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Whether `folder` belongs to a private session, also when nobody can say to which. Then nothing
/// that the user types for it may be kept as it is. It opens no vault, and for an ordinary folder
/// it only looks where the path leads.
pub fn is_private(data_dir: &Path, folder: &Path) -> bool {
    !matches!(
        session_in(&PrivateWorkspaces::new(data_dir), folder),
        Ok(None)
    )
}

fn session_in(all: &PrivateWorkspaces, folder: &Path) -> Result<Option<String>, Error> {
    let has_copies = |path: &Path| path.components().any(|part| part.as_os_str() == COPIES);
    // A link can lead to a copy as well.
    let is_elsewhere = !has_copies(folder) && resolve(folder).is_ok_and(|real| !has_copies(&real));
    match is_elsewhere {
        true => Ok(None),
        false => all.session_at(folder),
    }
}

impl View {
    /// The view of the session in `folder`, the project root of its run. For an ordinary one this
    /// only looks where the path leads.
    pub fn of(data_dir: &Path, folder: &Path) -> Self {
        let all = PrivateWorkspaces::new(data_dir);
        let (name, vault) = match session_in(&all, folder) {
            Ok(None) => return Self { session: None },
            Ok(Some(name)) if is_for_the_user() => {
                let vault = open(&all, &name).map_err(|why| why.to_string());
                (Some(name), vault)
            }
            Ok(name) => (name, Err("An agent works here.".to_owned())),
            Err(why) => (None, Err(why.to_string())),
        };
        let session = Some(Session { all, name, vault });
        Self { session }
    }

    pub fn is_private(&self) -> bool {
        self.session.is_some()
    }

    /// Why a private session shows pseudonyms, for the user.
    pub fn names_are_hidden(&self) -> Option<&str> {
        let vault = &self.session.as_ref()?.vault;
        vault.as_ref().err().map(String::as_str)
    }

    /// The name of the real folder of a private session, for the page.
    pub fn folder_name(&self) -> Option<String> {
        let session = self.session.as_ref()?;
        let name = session.name.as_deref()?;
        let folder = session.all.folder(name).ok()?;
        folder
            .file_name()
            .map(|one| one.to_string_lossy().into_owned())
    }

    fn vault(&self) -> Option<&Vault> {
        let vault = self.session.as_ref()?.vault.as_ref();
        vault.ok().map(Arc::as_ref)
    }

    fn turn_back(&self, text: &str) -> String {
        match self.vault() {
            Some(vault) => unmask(text, vault).text,
            None => text.to_owned(),
        }
    }

    /// A whole text.
    pub fn text(&self, text: &str) -> Shown<String> {
        Shown(self.turn_back(text))
    }

    /// Every text in `value`, such as the arguments of a tool, a question or a request. IDs and the
    /// folder of the session stay, since the screen gives them back to Dingo.
    pub fn all<T: Serialize + DeserializeOwned>(&self, value: T) -> Shown<T> {
        if self.vault().is_none() {
            return Shown(value);
        }
        let turned = serde_json::to_value(&value).and_then(|mut json| {
            self.turn_json(&mut json);
            serde_json::from_value(json)
        });
        Shown(turned.unwrap_or(value))
    }

    fn turn_json(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.turn_back(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.turn_json(item)),
            Value::Object(fields) => {
                let of_decision = ids_of_a_decision(fields);
                for (name, mut field) in std::mem::take(fields) {
                    let is_id = name == "id"
                        || name.ends_with("_id")
                        || name == "project_root"
                        || of_decision == Some(name.as_str());
                    // The names in here are IDs of parts of a diagram.
                    if let (true, Value::Object(parts)) = (name == "parts", &mut field) {
                        parts.values_mut().for_each(|part| self.turn_json(part));
                    } else if !is_id {
                        self.turn_json(&mut field);
                    }
                    // An agent can name a field after a question.
                    fields.insert(self.turn_back(&name), field);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// The events of a run that `wanted` picks, out of `events`, which are all of them in order. The
    /// text of an agent comes in pieces, and a pseudonym can begin in one and end in the next. It
    /// then stands in the later one.
    ///
    /// While the agent `is_working`, the newest piece is left out as long as it can end in the
    /// middle of one. Ask again after the last event that you got.
    pub fn events(
        &self,
        mut events: Vec<StoredEvent>,
        is_working: bool,
        wanted: impl Fn(&StoredEvent) -> bool,
    ) -> Vec<Shown<StoredEvent>> {
        if self.vault().is_some() {
            cut_between_words(&mut events, is_working);
        }
        let events = events.into_iter().filter(wanted);
        events.map(|event| self.all(event)).collect()
    }

    /// For the events of a run as they happen.
    pub fn live(&self) -> Live {
        Live {
            view: self.clone(),
            stream: None,
        }
    }

    /// What each turn of `run` brought back to the folder of the user, oldest first.
    pub fn turns(&self, run: &RunRecord) -> Result<Vec<Shown<Turn>>, String> {
        let Some(session) = &self.session else {
            return Ok(Vec::new());
        };
        // These names never came through the vault.
        session.vault.as_ref().map_err(String::clone)?;
        let name = session.name.as_deref().unwrap_or_default();
        let mut turns = session.all.turns(name).map_err(|err| err.to_string())?;
        turns.retain(|turn| turn.run_id == run.id);
        Ok(turns.into_iter().map(|turn| self.all(turn)).collect())
    }

    /// The file in the masked copy that the user knows as `shown`.
    pub fn file_in_copy(&self, shown: &Path) -> Option<PathBuf> {
        let session = self.session.as_ref()?;
        let name = session.name.as_deref()?;
        let turn_back = |name: &str| self.turn_back(name);
        (session.all).file_shown_as(name, shown, turn_back)
    }
}

/// The field that names options or parts by their IDs, when `fields` are a question, an answer or a
/// diagram, see [`decisions`](crate::store::decisions). In a tool the same field can have a text.
fn ids_of_a_decision(fields: &Map<String, Value>) -> Option<&'static str> {
    let is_list = |name: &str| fields.get(name).is_some_and(Value::is_array);
    if is_list("options") && fields.contains_key("title") && fields.contains_key("recommended") {
        Some("recommended")
    } else if is_list("options") && fields.get("action").is_some_and(|it| it == "answer") {
        Some("options")
    } else if is_list("parts") && is_list("links") {
        Some("links")
    } else {
        None
    }
}

/// Whose text it is, and whether it is a thought.
type Stream = (String, bool);

enum Part<'e> {
    /// A piece of what an agent says or thinks.
    Piece(Stream, &'e mut String),
    /// It does not end what the agent says.
    Beside,
    Other,
}

impl<'e> Part<'e> {
    fn of(role: &str, event: &'e mut AgentEvent) -> Self {
        match event {
            _ if matches!(role, "user" | "system") => Self::Beside,
            AgentEvent::TextDelta { text } => Self::Piece((role.to_owned(), false), text),
            AgentEvent::Thinking { text } => Self::Piece((role.to_owned(), true), text),
            AgentEvent::Usage { .. } => Self::Beside,
            _ => Self::Other,
        }
    }
}

/// Moves the end of each piece that can be a part of a pseudonym to the beginning of the next one.
fn cut_between_words(events: &mut Vec<StoredEvent>, is_working: bool) {
    let mut open: Option<(usize, Stream, Pieces)> = None;
    let end = |events: &mut Vec<StoredEvent>, open: Option<(usize, Stream, Pieces)>| {
        let Some((at, _, pieces)) = open else { return };
        let event = &mut events[at];
        if let Part::Piece(_, text) = Part::of(&event.role, &mut event.event) {
            text.push_str(&pieces.finish());
        }
    };
    for at in 0..events.len() {
        let event = &mut events[at];
        match Part::of(&event.role, &mut event.event) {
            Part::Beside => {}
            Part::Other => end(events, open.take()),
            Part::Piece(stream, text) => {
                let same = open.take_if(|(_, last, _)| *last == stream);
                let mut pieces = same.map(|(_, _, pieces)| pieces).unwrap_or_default();
                *text = pieces.push(text);
                end(events, open.replace((at, stream, pieces)));
            }
        }
    }
    let Some((at, stream, pieces)) = open else {
        return;
    };
    let held = pieces.finish();
    if is_working && !held.is_empty() {
        events.truncate(at);
        return;
    }
    let mut rest = Pieces::default();
    rest.push(&held);
    end(events, Some((at, stream, rest)));
}

/// Turns events back one by one. Text can come out with a later event than it came in with.
pub struct Live {
    view: View,
    stream: Option<(Stream, Pieces)>,
}

impl Live {
    /// Takes the next event, and gives what the user can see now, each with its role.
    pub fn next(&mut self, role: &str, mut event: AgentEvent) -> Vec<(String, Shown<AgentEvent>)> {
        let mut out = Vec::new();
        if self.view.vault().is_none() {
            return vec![(role.to_owned(), Shown(event))];
        }
        match Part::of(role, &mut event) {
            Part::Beside => {}
            Part::Other => out.extend(self.finish()),
            Part::Piece(stream, text) => {
                if self
                    .stream
                    .as_ref()
                    .is_some_and(|(last, _)| *last != stream)
                {
                    out.extend(self.finish());
                }
                let new = || (stream, Pieces::default());
                let (_, pieces) = self.stream.get_or_insert_with(new);
                *text = pieces.push(text);
                if text.is_empty() {
                    return out;
                }
            }
        }
        out.push((role.to_owned(), self.view.all(event)));
        out
    }

    /// What was held back. Call it at the end, also when the answer breaks off.
    pub fn finish(&mut self) -> Option<(String, Shown<AgentEvent>)> {
        let ((role, is_thought), pieces) = self.stream.take()?;
        let text = pieces.finish();
        let event = match is_thought {
            _ if text.is_empty() => return None,
            true => AgentEvent::Thinking { text },
            false => AgentEvent::TextDelta { text },
        };
        Some((role, self.view.all(event)))
    }
}

static IS_DAEMON: AtomicBool = AtomicBool::new(false);

/// This process gives agents their work, so it never sees a real name of a private session but in
/// what the user types.
pub(crate) fn never_in_this_process() {
    IS_DAEMON.store(true, Ordering::Relaxed);
}

fn is_for_the_user() -> bool {
    static IS_INSIDE: OnceLock<bool> = OnceLock::new();
    !IS_DAEMON.load(Ordering::Relaxed)
        && crate::tools::current_run_context().is_none()
        && !crate::private_run::is_private()
        && !*IS_INSIDE.get_or_init(crate::trust::inside_run)
}

struct Open {
    vault: Arc<Vault>,
    /// Of the file, when it was read.
    state: (Option<SystemTime>, u64),
    used: Instant,
}

fn opened() -> MutexGuard<'static, HashMap<PathBuf, Open>> {
    static OPENED: OnceLock<Mutex<HashMap<PathBuf, Open>>> = OnceLock::new();
    let opened = OPENED.get_or_init(Mutex::default).lock();
    opened.unwrap_or_else(|err| err.into_inner())
}

/// The lock is held while a vault is read, so that a page with several requests asks the key store
/// once.
fn open(
    all: &PrivateWorkspaces,
    session: &str,
) -> Result<Arc<Vault>, crate::private_workspace::Error> {
    let path = all.vault_path(session)?;
    let file = std::fs::metadata(&path)?;
    let state = (file.modified().ok(), file.len());
    let mut opened = opened();
    if let Some(open) = opened.get_mut(&path).filter(|open| open.state == state) {
        open.used = Instant::now();
        return Ok(Arc::clone(&open.vault));
    }
    let vault = Arc::new(all.read_vault(&path)?);
    if opened.is_empty() {
        std::thread::spawn(forget_unused);
    }
    let (kept, used) = (Arc::clone(&vault), Instant::now());
    let open = Open {
        vault: kept,
        state,
        used,
    };
    opened.insert(path, open);
    Ok(vault)
}

/// Runs while a vault is open.
fn forget_unused() {
    loop {
        std::thread::sleep(KEPT / 10);
        let mut opened = opened();
        opened.retain(|_, open| open.used.elapsed() < KEPT);
        if opened.is_empty() {
            return;
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
