//! The web side of a private session before and after the chat.
//!
//! The calls follow the order at the top of `private_workspace.rs`: prepare, confirm the headers,
//! answer the columns, leave a table hidden, answer the names, start when ready, and delete the
//! copy. Nothing here logs a request or a response: they can hold real names, the name list and
//! the real folder.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use dingo_core::private_chat;
use dingo_core::private_workspace::columns::{self, Holds, Place};
use dingo_core::private_workspace::names::Answered;
use dingo_core::private_workspace::{Added, Error, Prepared, PrivateWorkspaces, Report, StartLock};
use serde_json::{json, Value};

use super::{expand_home, json_error, parse_json_body};

type Reply = (u16, String);

fn status_of(err: &Error) -> u16 {
    match err {
        Error::NoFolder
        | Error::HoldsHome
        | Error::HoldsDingo
        | Error::KeyPlace
        | Error::BadSession
        | Error::NoTable
        | Error::UnclearEdit(_)
        | Error::Mask(_) => 400,
        Error::Io(_) => 500,
        Error::NotMac
        | Error::CannotClose
        | Error::OtherFolder
        | Error::Busy
        | Error::Started
        | Error::NoRecord
        | Error::Damaged
        | Error::Secret
        | Error::Unclear
        | Error::NotReady
        | Error::Moved
        | Error::NoCopy
        | Error::Unread
        | Error::Place
        | Error::Working => 409,
    }
}

fn failed(err: Error) -> Reply {
    (status_of(&err), json_error(&err.to_string()))
}

fn bad_request(message: &str) -> Reply {
    (400, json_error(message))
}

fn no_session() -> Reply {
    (404, json_error("This is no private session."))
}

fn parse_body(body: &str) -> Result<Value, Reply> {
    parse_json_body(body)
}

fn session_of(val: &Value) -> Result<String, Reply> {
    let session = val
        .get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|one| !one.is_empty());
    session
        .map(str::to_owned)
        .ok_or_else(|| bad_request("session is required"))
}

fn folder_of(val: &Value) -> Result<PathBuf, Reply> {
    let raw = val
        .get("folder")
        .or_else(|| val.get("project_root"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|one| !one.is_empty());
    let Some(raw) = raw else {
        return Err(bad_request("folder is required"));
    };
    let folder = expand_home(raw);
    fs::canonicalize(&folder).map_err(|_| (400, json_error(&Error::NoFolder.to_string())))
}

fn places_of(val: &Value) -> Result<Vec<Place>, Reply> {
    let Some(raw) = val.get("tables") else {
        return Err(bad_request("tables is required"));
    };
    serde_json::from_value::<Vec<Place>>(raw.clone())
        .map_err(|_| bad_request("tables must be a list of tables"))
}

fn pending_version_of(val: &Value) -> Option<String> {
    val.get("pending_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(str::to_owned)
}

fn require_existing(all: &PrivateWorkspaces, session: &str) -> Result<(), Reply> {
    match all.stage(session) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(no_session()),
        Err(err) => Err(failed(err)),
    }
}

fn busy_sessions() -> &'static Mutex<BTreeSet<(PathBuf, String)>> {
    static BUSY: OnceLock<Mutex<BTreeSet<(PathBuf, String)>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Keeps one request at a time on the same session, from its first preparation until a chat or the
/// preparation itself starts.
struct SessionGuard {
    key: (PathBuf, String),
}

impl SessionGuard {
    fn acquire(data_dir: &Path, session: &str) -> Result<Self, Reply> {
        let key = (data_dir.to_path_buf(), session.to_owned());
        let mut busy = busy_sessions()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if !busy.insert(key.clone()) {
            return Err(failed(Error::Busy));
        }
        drop(busy);
        Ok(Self { key })
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut busy = busy_sessions()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        busy.remove(&self.key);
    }
}

/// The lock held from the preparation before a start until the daemon accepts or refuses it.
pub(super) struct StartGuard {
    _request: SessionGuard,
    lock: StartLock,
}

impl StartGuard {
    /// Keeps the copy before the start leaves Dingo.
    pub(super) fn protect_start(&self) -> Result<(), Error> {
        self.lock.mark_started()
    }

    /// Takes the protection back only for a start that was definitely refused or never sent.
    pub(super) fn clear_start(&self) -> Result<(), Error> {
        self.lock.clear_started()
    }
}

/// Prepares a new session, or prepares an existing one again with the same folder.
pub(super) fn prepare(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let folder = match folder_of(&val) {
        Ok(folder) => folder,
        Err(err) => return err,
    };
    let all = PrivateWorkspaces::new(data_dir);
    let existing = match val.get("session") {
        None | Some(Value::Null) => false,
        Some(Value::String(raw)) => {
            if raw.trim().is_empty() {
                return bad_request("session is required");
            }
            true
        }
        Some(_) => return bad_request("session must be a session id"),
    };
    let session = match val.get("session") {
        None | Some(Value::Null) => {
            let mut found = None;
            for _ in 0..4 {
                let id = uuid::Uuid::new_v4().simple().to_string();
                if matches!(all.stage(&id), Ok(None)) {
                    found = Some(id);
                    break;
                }
            }
            match found {
                Some(id) => id,
                None => return (500, json_error("Dingo could not name the private session.")),
            }
        }
        Some(Value::String(raw)) => raw.trim().to_owned(),
        Some(_) => unreachable!("checked above"),
    };
    let _guard = match SessionGuard::acquire(data_dir, &session) {
        Ok(guard) => guard,
        Err(err) => return err,
    };
    if existing {
        if let Err(err) = require_existing(&all, &session) {
            return err;
        }
    }
    match all.prepare(&session, &folder) {
        Ok(prepared) => (200, prepared_json(&session, &prepared)),
        Err(err) => failed(err),
    }
}

/// Confirms the header row of every listed table, all of them or none.
pub(super) fn confirm_headers(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let tables = match places_of(&val) {
        Ok(tables) => tables,
        Err(err) => return err,
    };
    let folder = match folder_of(&val) {
        Ok(folder) => folder,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let expected = pending_version_of(&val);
    change(
        data_dir,
        &session,
        &folder,
        expected.as_deref(),
        |all, prepared, folder| all.confirm_headers(prepared, folder, &tables),
    )
}

/// Keeps what the user says about the listed columns.
pub(super) fn answer_columns(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let Some(raw) = val.get("answers") else {
        return bad_request("answers is required");
    };
    let answers: Vec<columns::Answer> = match serde_json::from_value(raw.clone()) {
        Ok(answers) => answers,
        Err(_) => return bad_request("answers must be a list of column answers"),
    };
    if answers
        .iter()
        .any(|one| matches!(one.holds, Holds::Multiply))
    {
        return bad_request(
            "A column cannot be blurred by multiplication here. Choose hidden or open.",
        );
    }
    let folder = match folder_of(&val) {
        Ok(folder) => folder,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let expected = pending_version_of(&val);
    change(
        data_dir,
        &session,
        &folder,
        expected.as_deref(),
        |all, prepared, _| all.answer_columns(prepared, &answers),
    )
}

/// Leaves every table in the list hidden as a whole, without asking about it again.
pub(super) fn leave_hidden(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let tables = match places_of(&val) {
        Ok(tables) => tables,
        Err(err) => return err,
    };
    let folder = match folder_of(&val) {
        Ok(folder) => folder,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let expected = pending_version_of(&val);
    change(
        data_dir,
        &session,
        &folder,
        expected.as_deref(),
        |all, prepared, _| all.leave_hidden(prepared, &tables),
    )
}

/// Keeps the answers to "Are these names?" in the vault.
pub(super) fn answer_names(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let Some(raw) = val.get("answers") else {
        return bad_request("answers is required");
    };
    let answers: Vec<Answered> = match serde_json::from_value(raw.clone()) {
        Ok(answers) => answers,
        Err(_) => return bad_request("answers must be a list of name answers"),
    };
    let folder = match folder_of(&val) {
        Ok(folder) => folder,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let expected = pending_version_of(&val);
    change(
        data_dir,
        &session,
        &folder,
        expected.as_deref(),
        |all, prepared, _| all.answer_names(prepared, &answers).map(drop),
    )
}

/// Checks a started private session for files added after the copy was made, moves ready ones in,
/// and reports waiting files with their open questions.
pub(super) fn added(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let _guard = match SessionGuard::acquire(data_dir, &session) {
        Ok(guard) => guard,
        Err(err) => return err,
    };
    let all = PrivateWorkspaces::new(data_dir);
    if let Err(err) = require_existing(&all, &session) {
        return err;
    }
    match all.add_new_files(&session) {
        Ok(added) => (200, added_json(&session, &added)),
        Err(err) => failed(err),
    }
}

/// Applies one answer, prepares the copy again (or re-checks waiting files when a chat already
/// exists), and gives what is still open. For waiting files, `expected` must match the current
/// `pending_version`; otherwise the answer is not kept, and the page has to read the questions anew
/// with [`added`].
fn change(
    data_dir: &Path,
    session: &str,
    folder: &Path,
    expected: Option<&str>,
    answer: impl FnOnce(&PrivateWorkspaces, &Prepared, &Path) -> Result<(), Error>,
) -> Reply {
    let _guard = match SessionGuard::acquire(data_dir, session) {
        Ok(guard) => guard,
        Err(err) => return err,
    };
    let all = PrivateWorkspaces::new(data_dir);
    if let Err(err) = require_existing(&all, session) {
        return err;
    }
    match all.has_chat(session) {
        Ok(true) => {
            let added = match all.add_new_files(session) {
                Ok(added) => added,
                Err(err) => return failed(err),
            };
            let Some(pending) = added.pending.as_ref() else {
                return questions_changed("No new files are waiting for answers.");
            };
            match (added.pending_version.as_deref(), expected) {
                (Some(current), Some(sent)) if current == sent => {}
                _ => {
                    return questions_changed(
                        "Waiting files changed. Review the updated questions and answer again.",
                    )
                }
            }
            if let Err(err) = answer(&all, pending, folder) {
                return failed(err);
            }
            match all.add_new_files(session) {
                Ok(added) => (200, added_json(session, &added)),
                Err(err) => failed(err),
            }
        }
        Ok(false) => {
            let prepared = match all.prepare(session, folder) {
                Ok(prepared) => prepared,
                Err(err) => return failed(err),
            };
            if let Err(err) = answer(&all, &prepared, folder) {
                return failed(err);
            }
            match all.prepare(session, folder) {
                Ok(prepared) => (200, prepared_json(session, &prepared)),
                Err(err) => failed(err),
            }
        }
        Err(err) => failed(err),
    }
}

/// Checks that `session` exists and is ready, prepares its copy for `folder`, and keeps it locked
/// for starting a run in its masked folder. Any error means nothing may start.
pub(super) fn prepared_for_start(
    data_dir: &Path,
    session: &str,
    folder: &Path,
) -> Result<(Prepared, StartGuard), Reply> {
    if !cfg!(target_os = "macos") {
        return Err(failed(Error::NotMac));
    }
    let request = SessionGuard::acquire(data_dir, session)?;
    let all = PrivateWorkspaces::new(data_dir);
    require_existing(&all, session)?;
    let (prepared, lock) = all.prepare_to_start(session, folder).map_err(failed)?;
    if !prepared.ready {
        return Err(failed(Error::NotReady));
    }
    Ok((
        prepared,
        StartGuard {
            _request: request,
            lock,
        },
    ))
}

/// Deletes the copy and the record of a prepared session that has no chat yet.
pub(super) fn delete(data_dir: &Path, body: &str) -> Reply {
    let val = match parse_body(body) {
        Ok(val) => val,
        Err(err) => return err,
    };
    let session = match session_of(&val) {
        Ok(session) => session,
        Err(err) => return err,
    };
    let _guard = match SessionGuard::acquire(data_dir, &session) {
        Ok(guard) => guard,
        Err(err) => return err,
    };
    let all = PrivateWorkspaces::new(data_dir);
    match all.delete_prepared(&session) {
        Ok(()) => (
            200,
            json!({
                "ok": true,
                "session": session,
                "stays": private_chat::STAYS,
            })
            .to_string(),
        ),
        Err(Error::NoRecord) => no_session(),
        Err(Error::Started) => (
            409,
            json_error(
                "This private session already has a chat. Delete the chat to remove the copy.",
            ),
        ),
        Err(err) => failed(err),
    }
}

fn report_json(report: &Report) -> Value {
    let left: Vec<Value> = report
        .left
        .iter()
        .map(|one| {
            json!({
                "file": one.file,
                "inside": one.inside,
                "tiny": one.tiny,
                "unnamed": one.unnamed,
                "alone": one.alone,
            })
        })
        .collect();
    json!({
        "written": report.written,
        "free_text": report.free_text,
        "refused": report.refused,
        "left_out": report.left_out,
        "unruled": report.unruled,
        "counted": report.counted,
        "crossed": report.crossed,
        "dropped": report.dropped,
        "left": left,
        "replaced": report.replaced,
        "other_spelling": report.other_spelling,
        "unclear": report.unclear,
        "not_numbers": report.not_numbers,
        "not_searched": report.not_searched,
        "turned_back": report.turned_back,
        "unknown": report.unknown,
    })
}

/// The things the user has to see, with the names: only for the page, never for a log.
fn prepared_value(prepared: &Prepared) -> Value {
    let open_columns: Vec<&str> = prepared
        .open_columns()
        .map(|one| one.name.as_str())
        .collect();
    let unconfirmed: Vec<_> = prepared.unconfirmed_tables().collect();
    let mut columns = serde_json::to_value(prepared.columns()).unwrap_or_else(|_| json!({}));
    if let Some(list) = columns.get_mut("columns").and_then(Value::as_array_mut) {
        for column in list {
            let default = match column.get("guess").and_then(Value::as_str) {
                Some("person") => "person",
                Some("company") => "company",
                Some("open") => "keep",
                _ => "code",
            };
            if let Some(map) = column.as_object_mut() {
                map.insert("default_holds".to_owned(), json!(default));
            }
        }
    }
    json!({
        "work": prepared.work,
        "ready": prepared.ready,
        "unconfirmed_tables": unconfirmed,
        "open_columns": open_columns,
        "columns": columns,
        "names": prepared.names,
        "report": report_json(&prepared.report),
    })
}

fn prepared_json(session: &str, prepared: &Prepared) -> String {
    let mut value = prepared_value(prepared);
    if let Some(map) = value.as_object_mut() {
        map.insert("session".to_owned(), json!(session));
    }
    value.to_string()
}

fn added_json(session: &str, added: &Added) -> String {
    let pending = added.pending.as_ref().map(prepared_value);
    json!({
        "session": session,
        "state": added.state(),
        "added": added.added,
        "waiting": added.waiting,
        "not_added": added.not_added,
        "changed_originals": added.changed_originals,
        "pending": pending,
        "pending_version": added.pending_version,
    })
    .to_string()
}

/// The refusal of an answer to questions that are no longer the current ones. An error can end up in
/// a log or a notice, so it holds no names: the questions come from [`added`] alone.
fn questions_changed(message: &str) -> Reply {
    let body = json!({ "error": message, "code": "questions_changed" });
    (409, body.to_string())
}
