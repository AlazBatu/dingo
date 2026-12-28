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

use serde::{Deserialize, Serialize};

use crate::engine::EngineError;
use crate::private_workspace::{find, Error, PrivateWorkspaces};
use crate::store::StoreError;

/// How every refusal of this door begins, so that a screen can keep the text.
pub const NOT_SENT: &str = "Your text was not sent, and Dingo did not store it.";

/// Text as the user typed it. It can have real names in it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserText {
    text: String,
    #[serde(skip)]
    masked: Option<Masked>,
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
        Self { text, masked: None }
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
}

/// The same for several texts, which all get in or none.
pub(crate) fn accept_all(
    data_dir: &Path,
    folder: &Path,
    texts: &[&UserText],
) -> Result<Vec<Accepted>, NotSent> {
    let Some(found) = find(Some(data_dir), folder)? else {
        let as_typed = texts.iter().map(|text| text.typed().into());
        return Ok(as_typed.map(Accepted).collect());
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
        Accepted(UserText {
            text: masked.text,
            masked: Some(Masked {
                session: found.session.clone(),
                left: masked.left,
            }),
        })
    });
    Ok(accepted.collect())
}

impl Accepted {
    pub fn text(&self) -> &str {
        &self.0.text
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
