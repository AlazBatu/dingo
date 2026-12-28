//! The texts of a chat about a masked folder: a message of the user on its way to the agent, and the
//! answer on its way back.
//!
//! [`mask`] gives a message the pseudonyms that the copy of the folder has, and [`unmask`] turns an
//! answer back. An answer often comes in pieces, and a pseudonym can be cut in two: `Kiş` and
//! `i_014'e`. Put the pieces through [`Pieces`] first, and turn back what it gives. Turned back one
//! by one, `i_014` is nobody, and `Kişi_01` of `Kişi_014` can be somebody else.
//!
//! The vault only knows names that a table, the user or an earlier text gave it. Somebody whom the
//! user names here for the first time is not found. [`suspects::list`](crate::suspects::list) on
//! the masked text says what can still be a name.

use std::collections::BTreeSet;
use std::fmt;

use crate::edit::{line_number, one_line_end, Before};
use crate::fold;
use crate::folder::{holds_key, look};
use crate::leak::Numbers;
use crate::rules::Rules;
use crate::turn::{Masker, Turn as _, Unmasker};
use crate::vault::Vault;
use crate::{Error, Result};

/// A text that the agent can have. Its `Debug` output does not show it, because a name that nobody
/// knows can be left in it.
#[derive(Clone, PartialEq, Eq)]
pub struct Masked {
    pub text: String,
    /// Places where a value of the vault can still be: a first name alone, a short name inside
    /// another word. See [`Left`](crate::Left).
    pub left: u64,
}

/// A text for the eyes of the user. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Unmasked {
    pub text: String,
    /// How many pseudonyms were turned back.
    pub turned_back: u64,
    /// Pseudonyms that the vault does not know. They stay as they are.
    pub unknown: BTreeSet<String>,
}

impl fmt::Debug for Masked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Masked")
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Unmasked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Unmasked")
            .field("turned_back", &self.turned_back)
            .field("unknown", &self.unknown.len())
            .finish_non_exhaustive()
    }
}

/// Masks one text like a txt file in the folder. `rules` are those of the folder, because the names
/// of their columns stay. The vault has to be open to write: every pseudonym is saved in it before
/// the text is given back.
///
/// An error means that the text must not go to the agent. It does not have the text in it.
pub fn mask(text: &str, rules: &Rules, vault: &mut Vault) -> Result<Masked> {
    mask_with(text, rules, vault, |masker| {
        Ok(masker.free(text).unwrap_or_else(|| text.to_owned()))
    })
}

/// A text file of the copy that the user has changed by hand.
#[derive(Clone, Copy)]
pub struct Edit<'a> {
    /// The file as it is in the copy.
    pub copy: &'a str,
    /// Whether the user saw the real names in it, as [`unmask`] gives them, or the pseudonyms.
    pub names_shown: bool,
    /// What the user has made of it.
    pub text: &'a str,
}

/// Like [`mask`] for a changed file, and stricter: whatever is hidden in the file stays hidden
/// wherever it is now, also a value that is too short for [`mask`], such as `LG` or `42`. A short
/// value that a rule or the user named is hidden too when it is new in this file.
///
/// [`Error::Unclear`] means that nobody can say which pseudonym a value has. Then, as after every
/// error, nothing may be written.
pub fn mask_edit(edit: &Edit<'_>, rules: &Rules, vault: &mut Vault) -> Result<Masked> {
    let Edit { text, .. } = *edit;
    // A field of a page has only one kind of line end.
    let copy = match text.contains('\r') {
        true => edit.copy.to_owned(),
        false => one_line_end(edit.copy),
    };
    let before = Before::new(&copy, edit.names_shown, vault);
    let is_same = before.shown == text;
    let masked = mask_with(text, rules, vault, |masker| {
        if is_same {
            return Ok(edit.copy.to_owned());
        }
        masker.edited(&before, text).map_err(|places| {
            let lines = places.into_iter().map(|at| line_number(text, at));
            Error::Unclear(lines.collect::<BTreeSet<_>>().into_iter().collect())
        })
    })?;
    // The user must find what they wrote when they open it again.
    let back = |text: &str| one_line_end(&unmask(text, vault).text);
    let wanted = match edit.names_shown {
        true => one_line_end(text),
        false => back(text),
    };
    if back(&masked.text) != wanted {
        let why = "it would not come back as you wrote it";
        return Err(Error::Text(why.to_owned()));
    }
    Ok(masked)
}

fn mask_with(
    text: &str,
    rules: &Rules,
    vault: &mut Vault,
    turn: impl FnOnce(&mut Masker<'_>) -> Result<String>,
) -> Result<Masked> {
    if vault.has_key_in(text) {
        return Err(Error::Text(holds_key().0));
    }
    let mut masker = Masker::new(vault);
    masker.start_file(0);
    rules.shown().for_each(|name| masker.show(name));
    masker.free(text);
    let mut search = masker.finish_learning();
    masker.start_file(0);
    let masked = turn(&mut masker)?;
    vault.save()?;
    let seen = look(&mut search, vault, &masked, Numbers::All);
    if seen.leaks > 0 {
        let why = "a real value is left in it";
        return Err(Error::Text(why.to_owned()));
    }
    Ok(Masked {
        text: masked,
        left: seen.left(),
    })
}

/// Turns every pseudonym in `text` back that the vault knows. For an answer that is not complete
/// yet see [`Pieces`].
pub fn unmask(text: &str, vault: &Vault) -> Unmasked {
    let mut unmasker = Unmasker::new(vault);
    let turned = unmasker.free(text);
    Unmasked {
        text: turned.unwrap_or_else(|| text.to_owned()),
        turned_back: unmasker.turned,
        unknown: unmasker.unknown,
    }
}

/// Holds back the end of an unfinished answer as long as it can be a part of a pseudonym, which is
/// at most its last word.
///
/// ```
/// # use dingo_mask::chat::Pieces;
/// let mut pieces = Pieces::default();
/// assert_eq!(pieces.push("Bunu Kiş"), "Bunu ");
/// assert_eq!(pieces.push("i_01"), "");
/// assert_eq!(pieces.push("4'e sor"), "Kişi_014'e ");
/// assert_eq!(pieces.finish(), "sor");
/// ```
///
/// Everything it gives goes through [`unmask`]. Together that is the same text as the whole answer
/// turned back at once.
#[derive(Default)]
pub struct Pieces {
    held: String,
}

impl Pieces {
    /// Takes the next piece, and gives what is ready to be turned back. That can be nothing.
    pub fn push(&mut self, piece: &str) -> String {
        // A `\` can stand before the line of a pseudonym, and one can touch the next.
        let goes_on = |c: char| fold::in_word(c) || c == '_' || c == '\\';
        let ready = piece.trim_end_matches(goes_on).len();
        if ready == 0 {
            self.held.push_str(piece);
            return String::new();
        }
        let mut whole = std::mem::replace(&mut self.held, piece[ready..].to_owned());
        whole.push_str(&piece[..ready]);
        whole
    }

    /// Gives what was held back. Call it when the answer is complete, and also when it breaks off.
    pub fn finish(self) -> String {
        self.held
    }
}

impl fmt::Debug for Pieces {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pieces").finish_non_exhaustive()
    }
}
