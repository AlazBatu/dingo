//! The one door for what the user writes. In a private session the known names become pseudonyms
//! here, before the text is stored, logged, put into an event or sent.
//!
//! [`UserText`] is what somebody typed. Nobody outside of this crate can read it, and its `Debug`
//! output does not show it. [`UserText::accept`] turns it into an [`Accepted`] for one folder,
//! which is the only form that the engine, the inbox, the chat and the decisions take.
//!
//! The door does not find a name that the vault does not know. [`Accepted::left`] counts the places
//! where a known one can still be.
//!
//! The way back, for the eyes of the user, is [`private_view`](crate::private_view).

use std::fmt;
use std::path::Path;

use dingo_mask::chat::Edit;
use serde::{Deserialize, Serialize};

use crate::engine::EngineError;
use crate::private_workspace::{find, Brought, Error, PrivateWorkspaces};
use crate::store::{RunRecord, SqliteStore, StoreError};

/// How every refusal of this door begins, so that a screen can keep the text.
pub const NOT_SENT: &str = "Your text was not sent, and Dingo did not store it.";

/// Said when a picture, a meeting or another file is added for a private session.
pub const ATTACHMENTS_REFUSED: &str =
    "Attachments cannot be added in a private session, since nothing can hide the names in them. Nothing was saved.";

/// What the user is told when the last chat in a private session is deleted.
pub const STAYS: &str = "The masked copy is deleted. The results in your folder, the encrypted list of names and your answers about the folder stay.";

/// Text as the user typed it. It can have real names in it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserText {
    text: String,
    #[serde(skip)]
    masked: Option<Masked>,
    #[serde(skip)]
    written_ms: Option<i64>,
}

#[derive(Clone, PartialEq, Eq)]
struct Masked {
    session: String,
    left: u64,
}

/// Text of the user that may be stored and sent in one folder.
#[derive(Clone, PartialEq, Eq)]
pub struct Accepted(UserText);

impl fmt::Debug for UserText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserText").finish_non_exhaustive()
    }
}

impl fmt::Debug for Accepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Accepted");
        out.field("left", &self.left()).finish_non_exhaustive()
    }
}

impl From<String> for UserText {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for UserText {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<Accepted> for UserText {
    fn from(text: Accepted) -> Self {
        text.0
    }
}

impl UserText {
    /// Says when the user wrote it, for a message that had to wait before it was sent.
    pub fn written_at(mut self, ms: Option<i64>) -> Self {
        self.written_ms = ms;
        self
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// The text without the door, for what is neither stored nor sent.
    pub(crate) fn typed(&self) -> &str {
        &self.text
    }

    /// Lets the text into `folder`. After an error nothing of it is stored, and the caller still
    /// has it. Text that this session has accepted before goes through as it is.
    ///
    /// Outside of a private session this only looks at the path.
    pub fn accept(&self, data_dir: &Path, folder: &Path) -> Result<Accepted, NotSent> {
        Ok(accept_all(data_dir, folder, &[self])?.remove(0))
    }

    /// Like [`accept`](Self::accept) for what the user has made of a text file in `folder`. `copy`
    /// is the file as it is on the disk, and `names_shown` says whether the user saw the real names
    /// in it. What is hidden there stays hidden, also a value that is too short for a message.
    pub fn accept_edit(
        &self,
        data_dir: &Path,
        folder: &Path,
        copy: &str,
        names_shown: bool,
    ) -> Result<Accepted, NotSent> {
        let Some(found) = find(Some(data_dir), folder)? else {
            return Ok(Accepted(self.typed().into()));
        };
        let edit = Edit {
            copy,
            names_shown,
            text: self.typed(),
        };
        let masked = PrivateWorkspaces::new(&found.data).mask_edit(&found.session, &edit)?;
        Ok(Accepted::masked(masked, &found.session))
    }
}

/// The same for several texts, which all get in or none.
pub(crate) fn accept_all(
    data_dir: &Path,
    folder: &Path,
    texts: &[&UserText],
) -> Result<Vec<Accepted>, NotSent> {
    let Some(found) = find(Some(data_dir), folder)? else {
        let as_typed = texts.iter().map(|text| {
            let typed = UserText::from(text.typed());
            Accepted(typed.written_at(text.written_ms))
        });
        return Ok(as_typed.collect());
    };
    let is_new = |text: &&&UserText| {
        let session = text.masked.as_ref().map(|masked| &masked.session);
        !text.is_blank() && session != Some(&found.session)
    };
    let new: Vec<_> = texts.iter().filter(is_new).map(|it| it.typed()).collect();
    let mut masked = match new.is_empty() {
        true => Vec::new(),
        false => PrivateWorkspaces::new(&found.data).mask(&found.session, &new)?,
    }
    .into_iter();
    let accepted = texts.iter().map(|text| {
        if !is_new(&text) {
            return Accepted(UserText::clone(text));
        }
        let masked = masked.next().expect("each new text was masked");
        let accepted = Accepted::masked(masked, &found.session);
        Accepted(accepted.0.written_at(text.written_ms))
    });
    Ok(accepted.collect())
}

impl Accepted {
    fn masked(masked: dingo_mask::chat::Masked, session: &str) -> Self {
        Self(UserText {
            text: masked.text,
            masked: Some(Masked {
                session: session.to_owned(),
                left: masked.left,
            }),
            written_ms: None,
        })
    }

    pub fn text(&self) -> &str {
        &self.0.text
    }

    pub(crate) fn written_ms(&self) -> Option<i64> {
        self.0.written_ms
    }

    pub fn into_text(self) -> String {
        self.0.text
    }

    /// Places where a known name can still be, such as a first name alone. `None` outside of a
    /// private session.
    pub fn left(&self) -> Option<u64> {
        self.0.masked.as_ref().map(|masked| masked.left)
    }
}

/// What the user hears about [`Accepted::left`], or nothing when all is well.
pub fn about_left(left: Option<u64>) -> Option<String> {
    let places = match left? {
        0 => return None,
        1 => "1 place".to_owned(),
        left => format!("{left} places"),
    };
    Some(format!("Your text may still show a name at {places}."))
}

/// Why a text did not get through the door, without a name in it.
#[derive(Debug, thiserror::Error)]
#[error("{NOT_SENT} {0}")]
pub struct NotSent(#[from] Error);

impl From<NotSent> for EngineError {
    fn from(why: NotSent) -> Self {
        Self::PrivateFolders(why.to_string())
    }
}

impl From<NotSent> for StoreError {
    fn from(why: NotSent) -> Self {
        Self::InvalidData(why.to_string())
    }
}

impl From<NotSent> for std::io::Error {
    fn from(why: NotSent) -> Self {
        Self::other(why.to_string())
    }
}

/// Refuses to keep something in Dingo for a private session that its chat does not need, such as
/// a note: other sessions would read it.
pub fn refuse_to_keep(data_dir: &Path, folder: &Path, what: &str) -> Result<(), String> {
    match find(Some(data_dir), folder) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(format!(
            "{what} cannot be kept for a private session, since other sessions would read it. Nothing was stored."
        )),
        Err(why) => Err(why.to_string()),
    }
}

/// Tries once more to bring the results of the last turn into the folder of the user. Gives a line
/// for the user, without a name in it.
pub fn bring_results_again(
    store: &SqliteStore,
    data_dir: &Path,
    run_id: &str,
) -> Result<String, String> {
    let run = store.get_run(run_id).map_err(|err| err.to_string())?;
    let run = run.ok_or("This session no longer exists.")?;
    let all = PrivateWorkspaces::new(data_dir);
    let found = all.session_at(&run.project_root);
    let session = found.map_err(|err| err.to_string())?;
    let session = session.ok_or("This is no private session.")?;
    if runs_in_copy(store, &all, &session)?.iter().any(is_at_work) {
        return Err(Error::Working.to_string());
    }
    // The daemon is another process, and could begin the next turn while the files are read.
    let _no_turn = all.stop_turns(&session).map_err(|err| err.to_string())?;
    let events = store.list_events(run_id).map_err(|err| err.to_string())?;
    // Dingo itself says something after the end of a turn.
    let of_turn = events.iter().rfind(|event| event.role != "system");
    let turn = all.bring_again(&session, run_id, of_turn.map_or(-1, |event| event.seq));
    let turn = turn.map_err(|err| err.to_string())?;
    match turn.brought {
        Brought::Back(_) => Ok(turn.to_string()),
        Brought::Missing { why } => Err(why),
    }
}

/// A fork works in the same copy, and so does a run in a folder inside of it.
fn runs_in_copy(
    store: &SqliteStore,
    all: &PrivateWorkspaces,
    session: &str,
) -> Result<Vec<RunRecord>, String> {
    let text = |err: StoreError| err.to_string();
    let mut runs = Vec::new();
    for root in store.project_roots().map_err(text)? {
        if matches!(all.session_at(&root), Ok(Some(found)) if found == session) {
            runs.extend(store.list_runs_for_project(&root).map_err(text)?);
        }
    }
    Ok(runs)
}

fn is_at_work(run: &RunRecord) -> bool {
    use crate::engine::RunStatus::{Queued, Reviewing, Running, Verifying};
    matches!(run.status, Queued | Running | Verifying | Reviewing)
}

/// Deletes the masked copy with the last run that works in it, before the run itself goes. Tells
/// the user what stays, or nothing when no copy was deleted. After an error the run must stay too,
/// and this can be called again.
pub fn delete_copy_of(
    store: &SqliteStore,
    data_dir: &Path,
    run: &RunRecord,
) -> Result<Option<&'static str>, String> {
    let all = PrivateWorkspaces::new(data_dir);
    let failed = |err: Error| format!("The session was not deleted. {err}");
    let Some(session) = all.session_at(&run.project_root).map_err(failed)? else {
        return Ok(None);
    };
    let in_copy = runs_in_copy(store, &all, &session)?;
    if in_copy.iter().any(|other| other.id != run.id) {
        return Ok(None);
    }
    all.delete(&session).map_err(failed)?;
    Ok(Some(STAYS))
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
