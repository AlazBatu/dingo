//! The question "Are these names?": what a masked text still says that can be the name of a person
//! or a company.
//!
//! The vault hides only what it knows. This goes the other way round: it knows the ordinary words,
//! and lists the rest for the user to decide. The list holds real words of the user, so it is for
//! their eyes and never for an agent.

mod context;
mod endings;
mod judge;
mod line;
mod words;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;

pub use judge::{sort_with, Judge, JudgeError, Judged};

use crate::fold;
use crate::pseudonym::Labels;
use endings::Letters;
use line::Line;

/// Something that can be a name, with all its places in one entry.
#[derive(Clone, PartialEq)]
pub struct Suspect {
    /// As the text writes it in its first place, without endings where they are plain to see.
    pub name: String,
    pub places: usize,
    pub example: Example,
    /// The strongest of the reasons in all its places.
    pub reason: Reason,
    /// What a [`Judge`] said, if one was asked.
    pub judged: Option<Judged>,
}

/// A few words around the first place with the strongest reason.
#[derive(Clone, PartialEq, Eq)]
pub struct Example {
    pub before: String,
    pub name: String,
    pub after: String,
}

/// Why something is on the list. The most likely names come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    Title,
    Company,
    CapitalsInARow,
    AlsoAName,
    EndingAfterApostrophe,
    UnknownCapital,
    UnknownWord,
    Capital,
    /// Also a name, but at the start of a sentence or in a text whose capitals say nothing.
    PerhapsAName,
    /// `ABB`, `KTS`
    ShortForm,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Title => "stands next to a title such as Bey or Hanım",
            Self::Company => "stands before a company ending such as A.Ş.",
            Self::CapitalsInARow => "several words with a capital in a row",
            Self::AlsoAName => "an ordinary word that is also a name",
            Self::EndingAfterApostrophe => "has its ending after an apostrophe, as names do",
            Self::UnknownCapital => "starts with a capital and is not an ordinary word",
            Self::UnknownWord => "not an ordinary word",
            Self::Capital => "has a capital in the middle of a sentence",
            Self::PerhapsAName => "an ordinary word that can be a name here",
            Self::ShortForm => "a short form in capitals",
        })
    }
}

impl fmt::Debug for Suspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Suspect")
            .field("places", &self.places)
            .field("reason", &self.reason)
            .field("judged", &self.judged)
            .finish_non_exhaustive()
    }
}

/// What the user has called harmless. It is never asked about again, in capitals or small letters,
/// with or without endings.
#[derive(Default)]
pub struct Harmless(HashSet<String>);

impl<'a> FromIterator<&'a str> for Harmless {
    fn from_iter<I: IntoIterator<Item = &'a str>>(names: I) -> Self {
        Self(names.into_iter().map(fold::same_value_key).collect())
    }
}

impl Harmless {
    fn has(&self, name: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let key = fold::same_value_key(name);
        let cuts = key.char_indices().map(|(at, _)| at).skip(1);
        self.0.contains(&key)
            || cuts
                .into_iter()
                .any(|at| self.0.contains(&key[..at]) && words::adds_endings(&key, &key[..at]))
    }
}

/// Everything in the masked `texts` that can be a name, the most likely first. `own_labels` are the
/// labels of pseudonyms that the rules of the user add.
pub fn list<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    own_labels: &[&str],
    harmless: &Harmless,
) -> Vec<Suspect> {
    let labels = Labels::new(own_labels.iter().copied());
    let mut found = Found::default();
    for text in texts {
        let letters = letters_of(text);
        for line in text.lines() {
            for (range, reason) in Line::read(line, &labels, letters).suspects(harmless) {
                found.add(line, range, reason);
            }
        }
    }
    found.join_endings();
    let mut all: Vec<_> = found.0.into_values().collect();
    all.sort_by_key(|(order, one)| (one.reason, std::cmp::Reverse(one.places), *order));
    all.into_iter().map(|(_, one)| one).collect()
}

/// How a text is to be read. One of some length without any letter that only Turkish has was typed
/// without them: `musteri` is meant to be `müşteri`.
fn letters_of(text: &str) -> Letters {
    let words = || text.split_whitespace();
    let is_english = |word: &&str| context::has(context::ENGLISH, &word.to_lowercase());
    let turkish = |c: char| "çğışöüÇĞİŞÖÜ".contains(c);
    if words().filter(is_english).count() * 10 > words().count() {
        Letters::English
    } else if words().nth(3).is_none() || text.contains(turkish) {
        Letters::Turkish
    } else {
        Letters::Plain
    }
}

/// The suspects by [`fold::same_value_key`], each with the order of its first place.
#[derive(Default)]
struct Found(HashMap<String, (usize, Suspect)>);

impl Found {
    fn add(&mut self, line: &str, range: Range<usize>, reason: Reason) {
        let name = &line[range.clone()];
        let order = self.0.len();
        let new = || Suspect {
            name: name.to_owned(),
            places: 0,
            example: Example::of(line, range.clone()),
            reason,
            judged: None,
        };
        let key = fold::same_value_key(name);
        let (_, one) = self.0.entry(key).or_insert_with(|| (order, new()));
        one.places += 1;
        if reason < one.reason {
            one.reason = reason;
            one.example = Example::of(line, range);
        }
    }

    /// Makes `Vestellden` a place of `Vestell`, if that is there too.
    fn join_endings(&mut self) {
        let mut keys: Vec<String> = self.0.keys().cloned().collect();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        for long in keys {
            let cuts = long.char_indices().map(|(at, _)| at).skip(2);
            let short = cuts
                .map(|at| &long[..at])
                .find(|short| self.0.contains_key(*short) && words::adds_endings(&long, short));
            let Some(short) = short else { continue };
            let Some((order, more)) = self.0.remove(&long) else {
                continue;
            };
            if let Some((first, one)) = self.0.get_mut(short) {
                one.places += more.places;
                *first = order.min(*first);
                if more.reason < one.reason {
                    one.reason = more.reason;
                    one.example = more.example;
                }
            }
        }
    }
}

impl Example {
    /// Letters on each side of the name.
    const SIDE: usize = 36;

    fn of(line: &str, range: Range<usize>) -> Self {
        let before = &line[..range.start];
        let after = &line[range.end..];
        let from = before.char_indices().rev().nth(Self::SIDE);
        let to = after.char_indices().nth(Self::SIDE);
        // Only whole words, so that a cut one does not look like another.
        let before = match from {
            None => before.trim_start().to_owned(),
            Some((at, _)) => {
                let part = &before[at..];
                let start = part.find(char::is_whitespace).unwrap_or(part.len());
                format!("… {}", part[start..].trim_start())
            }
        };
        let after = match to {
            None => after.trim_end().to_owned(),
            Some((at, _)) => {
                let part = &after[..at];
                let end = part.rfind(char::is_whitespace).unwrap_or(0);
                format!("{} …", part[..end].trim_end())
            }
        };
        let name = line[range].to_owned();
        Self {
            before,
            name,
            after,
        }
    }
}
