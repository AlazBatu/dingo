//! The question "Are these names?" about a masked folder: what is left in it that can be a name,
//! and what the user says about it.
//!
//! [`list`] reads the copy, the user decides, [`answer`] keeps that in the vault, and the next
//! [`mask`](crate::mask) hides the names. Nothing is hidden without an answer, and nothing here
//! changes the copy.
//!
//! A [`List`] holds real names. It is for the eyes of the user: do not log it, do not write it to a
//! file, and do not give it to an agent. Its `Debug` output has no name.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::folder::read_masked;
use crate::pseudonym::{COMPANY, PERSON};
use crate::rules::{Rule, Rules};
use crate::suspects::{Listing, Suspect};
use crate::turn::{Cell, Turn, Turned, Unmasker};
use crate::vault::Vault;
use crate::{alias, fold, Error, Result};

/// What the user says about a word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Answer {
    Person,
    Company,
    /// No name. It is not asked about again.
    Harmless,
}

impl Answer {
    /// The answer that [`parse`] reads from this word.
    pub fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "person" => Self::Person,
            "company" => Self::Company,
            "harmless" => Self::Harmless,
            _ => return None,
        })
    }

    pub(crate) fn label(self) -> Option<&'static str> {
        match self {
            Self::Person => Some(PERSON),
            Self::Company => Some(COMPANY),
            Self::Harmless => None,
        }
    }
}

/// An answer, with the word as the [`List`] has it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    pub name: String,
    pub answer: Answer,
}

impl fmt::Debug for Answered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answered")
            .field("answer", &self.answer)
            .finish_non_exhaustive()
    }
}

/// What a masked folder still holds. The names are real ones.
#[derive(Debug, Clone, Serialize)]
pub struct List {
    /// What nobody has answered yet, the most likely names first. A name that was confirmed comes
    /// back when it is there in small letters for the first time.
    pub open: Vec<Suspect>,
    /// What the user called a person or a company, and the copy still has. The folder was not
    /// masked again since, or the name is too short to be hidden in a text.
    pub still_there: Vec<Suspect>,
    /// Everything that the user has said so far, also about words that are not in this copy.
    pub answered: Vec<Answered>,
    /// Files that could not be read, and why. What they hold may be missing here.
    pub unread: Vec<(String, String)>,
}

/// Reads the copy at `masked`, which [`mask`](crate::mask) made with these rules and this vault.
pub fn list(masked: &Path, rules: &Rules, vault: &Vault) -> Result<List> {
    let harmless = vault.harmless();
    let labels = rules.labels().chain(vault.own_labels());
    let mut listing = Listing::new(labels, &harmless);
    listing.add_known_words(
        vault
            .answers()
            .filter(|one| one.answer != Answer::Harmless)
            .map(|one| one.name.as_str()),
    );
    let mut reader = Reader { listing, vault };
    let unread = read_masked(masked, rules, vault, &mut reader)?;
    let is_open = |one: &Suspect| !vault.has_answer(&one.name, one.small);
    let (open, still_there) = reader.listing.finish().into_iter().partition(is_open);
    Ok(List {
        open,
        still_there,
        answered: vault.answers().cloned().collect(),
        unread,
    })
}

/// Keeps `answers` in the vault, all of them or none. Each has to be about a word of `list` or one
/// that was answered before, so that a typing error is no answer. Of two about the same word the
/// last one counts. Gives how many say something new.
///
/// The copy stays as it is until the folder is masked again.
pub fn answer(list: &List, answers: &[Answered], vault: &mut Vault) -> Result<usize> {
    if answers.is_empty() {
        return Err(Error::Answers("there is none".to_owned()));
    }
    let listed = list.open.iter().chain(&list.still_there);
    let listed = listed.map(|one| (fold::same_value_key(&one.name), one));
    let listed: HashMap<_, _> = listed.collect();
    let mut known = Vec::new();
    let mut extras: Vec<(&String, Answer, bool)> = Vec::new();
    for (one, number) in answers.iter().zip(1..) {
        known.push(match listed.get(&fold::same_value_key(&one.name)) {
            // The word goes into the vault as the copy writes it.
            Some(listed) => {
                // Keep unlinked `also` spellings (e.g. `Zerkova` under `Zerkova Lojistik`,
                // `ahmet.y` under `Ahmet Yılmaz`) so answering the entry hides them at once.
                // Linked person short forms (`Selcen`, `Ardıçoğlu`, `A. Yılmaz`) are NOT stored
                // separately, so the engine links them to the same person.
                if let Some(label) = one.answer.label() {
                    let parent_forms = alias::forms(&listed.name, label);
                    for alt in &listed.also {
                        let alt_key: String = fold::loose(alt)
                            .chars()
                            .filter(|c| c.is_alphanumeric())
                            .collect();
                        let linked = parent_forms.iter().any(|(form, _)| *form == alt_key);
                        if !linked && vault.answer(alt).is_none() {
                            let alt_small = !alt.contains(char::is_uppercase);
                            extras.push((alt, one.answer, alt_small));
                        }
                    }
                }
                (&listed.name, one.answer, listed.small)
            }
            None if vault.answer(&one.name).is_some() => (&one.name, one.answer, false),
            None => {
                let why = format!("number {number} is not on the list");
                return Err(Error::Answers(why));
            }
        });
    }
    let new = known
        .iter()
        .filter(|(name, answer, small)| vault.keep_answer(name, *answer, *small))
        .count();
    for (name, answer, small) in extras {
        vault.keep_answer(name, answer, small);
    }
    vault.save()?;
    Ok(new)
}

/// Reads answers from text with one in each line: `person Deniz Kaya`, `company Vestell` or
/// `harmless Kutu`.
pub fn parse(input: &[u8]) -> Result<Vec<Answered>> {
    let text = std::str::from_utf8(input)
        .map_err(|_| Error::Answers("they are not written as UTF-8".to_owned()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let answers = lines.zip(1..).map(|(line, number)| {
        let one = line
            .split_once(char::is_whitespace)
            .and_then(|(word, name)| {
                Some(Answered {
                    name: name.trim().to_owned(),
                    answer: Answer::from_word(word)?,
                })
            });
        one.ok_or_else(|| {
            let why = "needs \"person\", \"company\" or \"harmless\", a space and the name";
            Error::Answers(format!("number {number} {why}"))
        })
    });
    answers.collect()
}

/// Goes to the same places as masking, and only collects what can be a name there.
pub(crate) struct Reader<'a> {
    listing: Listing<'a>,
    vault: &'a Vault,
}

impl Reader<'_> {
    /// Reads the name of a file or a folder, without the ending.
    pub fn file_name(&mut self, name: &str) {
        self.listing.read_file_name(name);
    }
}

impl Turn for Reader<'_> {
    fn masking(&self) -> bool {
        true
    }

    fn notes(&self) -> bool {
        false
    }

    fn real(&self, name: &str) -> String {
        Unmasker::new(self.vault).real(name)
    }

    fn cell(&mut self, _rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned> {
        match cell {
            Cell::Text(text) | Cell::Marked(text) | Cell::Plain(text, _) => self.listing.read(text),
            Cell::Number(_) => {}
        }
        None
    }

    fn whole(&mut self, _label: &'static str, text: &str) -> Option<String> {
        self.free(text)
    }

    fn free(&mut self, text: &str) -> Option<String> {
        self.listing.read(text);
        None
    }

    /// Every workbook names many fonts, and `Calibri` is nobody.
    fn font(&mut self, _name: &str) -> Option<String> {
        None
    }
}
