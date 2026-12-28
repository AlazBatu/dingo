//! What the hidden values become in a file of the copy that the user has changed by hand.
//!
//! The search for names forgives too much to be used here alone: it leaves `LG` and `42` open, as
//! they would be found everywhere. But in this file the agent has `Firma_072` for one of them, and
//! the user, who sees `LG`, does not know that. So the file as it was says what each value is.
//!
//! A text that stands for one pseudonym in the file keeps it wherever it is now. One that is hidden
//! at one place and open at another, or has two pseudonyms, cannot be told apart by its text alone.
//! A name with one pseudonym still keeps it; anything else is [`Fate::Unclear`], and nothing of it
//! may be written.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use crate::apart::{self, Touch};
use crate::detect::{Span, Who};
use crate::fold;
use crate::pseudonym::{self, Part, VALUE};
use crate::vault::Vault;

/// What stands at a place of the new text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// This text of the copy.
    Copy(String),
    /// A value to be hidden like any other.
    Hide(Who, String),
    /// Nobody can say which of several.
    Unclear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub range: Range<usize>,
    pub fate: Fate,
}

/// The file before the edit.
pub struct Before<'a> {
    copy: &'a str,
    /// What the user saw of it.
    pub shown: String,
    /// Each pseudonym, with its place in `shown` and in `copy`.
    pieces: Vec<(Range<usize>, Range<usize>)>,
    names_shown: bool,
}

impl<'a> Before<'a> {
    pub fn new(copy: &'a str, names_shown: bool, vault: &Vault) -> Self {
        let mut before = Self {
            copy,
            shown: String::new(),
            pieces: Vec::new(),
            names_shown,
        };
        let mut end = 0;
        for found in vault.labels().find(copy) {
            before.shown.push_str(&copy[end..found.range.start]);
            let start = before.shown.len();
            match vault.real(&found).filter(|_| names_shown) {
                Some((value, _)) => before.shown.push_str(&one_line_end(value)),
                None => before.shown.push_str(&copy[found.range.clone()]),
            }
            end = found.range.end;
            before.pieces.push((start..before.shown.len(), found.range));
        }
        before.shown.push_str(&copy[end..]);
        before
    }

    /// The place in the copy of a place in `shown`, unless it is in the middle of a value.
    fn in_copy(&self, at: usize) -> Option<usize> {
        let next = self.pieces.partition_point(|(shown, _)| shown.end <= at);
        if self.pieces.get(next).is_some_and(|(it, _)| it.start < at) {
            return None;
        }
        let last = next.checked_sub(1).map(|last| &self.pieces[last]);
        Some(last.map_or(at, |(shown, copy)| copy.end + (at - shown.end)))
    }

    /// What the copy has for a part of `shown`.
    fn form(&self, shown: Range<usize>) -> Option<&'a str> {
        Some(&self.copy[self.in_copy(shown.start)?..self.in_copy(shown.end)?])
    }

    /// The whole word around the value at `piece`: `Adalar` for the `Ada` in `Firma_072lar`.
    fn word(&self, piece: usize) -> Range<usize> {
        let (mut first, mut last) = (piece, piece);
        loop {
            let start = self.pieces[first].0.start;
            let end = self.pieces[last].0.end;
            let start = self.shown[..start].trim_end_matches(fold::in_word).len();
            let rest = self.shown[end..].trim_start_matches(fold::in_word).len();
            let end = self.shown.len() - rest;
            let before = first > 0 && self.pieces[first - 1].0.end > start;
            let after = self.pieces.get(last + 1);
            let after = after.is_some_and(|(next, _)| next.start < end);
            if !before && !after {
                return start..end;
            }
            first -= usize::from(before);
            last += usize::from(after);
        }
    }

    /// Everything in `text` that is a hidden value of this file, or a short one of the vault that
    /// this file does not have. In order and without overlap.
    pub fn places(&self, text: &str, vault: &Vault) -> Vec<Place> {
        let mut hidden: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for at in 0..self.pieces.len() {
            // Also where the value touches a word, which the search does not take for one.
            for range in [self.pieces[at].0.clone(), self.word(at)] {
                self.keep(&mut hidden, range);
            }
        }
        for range in Keys::new(hidden.keys().copied()).find(&self.shown) {
            self.keep(&mut hidden, range);
        }

        let mut short = vault.short_values();
        short.retain(|value, _| !hidden.contains_key(value.as_str()));
        // The agent has read it here, so it is no secret in this file.
        for range in Keys::new(short.keys().map(String::as_str)).find(&self.shown) {
            if self.form(range.clone()) == Some(&self.shown[range.clone()]) {
                short.remove(&self.shown[range]);
            }
        }

        let own_names = vault.labels().find(text).into_iter();
        let own_names = own_names.filter(|_| !self.names_shown);
        let mut found: Vec<_> = own_names.map(|found| found.range).collect();
        let keys = hidden.keys().copied();
        found.extend(Keys::new(keys.chain(short.keys().map(String::as_str))).find(text));
        found.sort_by_key(|range| (range.start, Reverse(range.end)));

        let mut places: Vec<Place> = Vec::new();
        let mut end = 0;
        for range in found {
            if range.start < end {
                continue;
            }
            let value = &text[range.clone()];
            let fate = if let Some(forms) = hidden.get(value) {
                let form = match forms.len() {
                    1 => forms.first().copied(),
                    _ => only_name(value, forms),
                };
                form.map_or(Fate::Unclear, |form| Fate::Copy(form.to_owned()))
            } else if let Some(names) = short.get(value) {
                if in_longer_number(text, &range) {
                    continue;
                }
                match names.len() {
                    1 => Fate::Copy(names.first().expect("there is one").clone()),
                    _ => Fate::Unclear,
                }
            } else {
                // A pseudonym that the user sees as one.
                Fate::Copy(value.to_owned())
            };
            let is_name = || {
                let found = vault.labels().find(value);
                matches!(&found[..], [one] if one.range == (0..value.len()))
            };
            // It was open. A shorter value in it can still be one.
            if matches!(&fate, Fate::Copy(form) if form == value) && !is_name() {
                continue;
            }
            end = range.end;
            places.push(stand_alone(text, Place { range, fate }));
        }
        places
    }

    /// Notes what the copy has for a part of `shown`.
    fn keep<'s>(&'s self, hidden: &mut HashMap<&'s str, BTreeSet<&'a str>>, range: Range<usize>) {
        if let Some(form) = self.form(range.clone()) {
            hidden.entry(&self.shown[range]).or_default().insert(form);
        }
    }
}

/// A name with one pseudonym is the same one also where it was left open. A number is not.
fn only_name<'a>(value: &str, forms: &BTreeSet<&'a str>) -> Option<&'a str> {
    let mut hidden = forms.iter().filter(|form| **form != value);
    let one = hidden.next().filter(|_| hidden.next().is_none());
    one.copied().filter(|_| value.contains(char::is_alphabetic))
}

/// The places of the edit and what the search for names has found, in order and without overlap.
/// The larger one says what it is.
pub fn join(places: Vec<Place>, spans: Vec<Span>) -> Vec<Place> {
    let mut all = places;
    all.extend(spans.into_iter().map(|span| Place {
        range: span.range,
        fate: Fate::Hide(span.who, span.label),
    }));
    // The sort is stable, so of two at one place that of the edit comes first.
    all.sort_by_key(|place| (place.range.start, Reverse(place.range.end)));
    let mut joined: Vec<Place> = Vec::new();
    for place in all {
        let Some(last) = joined
            .last_mut()
            .filter(|last| place.range.start < last.range.end)
        else {
            joined.push(place);
            continue;
        };
        if place.range == last.range {
            // Only somebody whom the names around it tell apart.
            if last.fate == Fate::Unclear && matches!(place.fate, Fate::Hide(Who::Known(..), _)) {
                last.fate = place.fate;
            }
        } else if place.range.end > last.range.end {
            last.range.end = place.range.end;
            last.fate = Fate::Hide(Who::New, VALUE.to_owned());
        }
    }
    joined
}

/// The number of the line with the place at `at`, for the user.
pub fn line_number(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

/// The text as a page gives it back from a field.
pub fn one_line_end(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Nobody would find `Firma_072` again in `telFirma_072` or `Firma_0725`. Such a word is another
/// value, which is hidden as a whole.
fn stand_alone(text: &str, place: Place) -> Place {
    let Range { start, end } = place.range;
    let (before, after) = (&text[..start], &text[end..]);
    let word = before.trim_end_matches(fold::in_word).len();
    let ends_with_name = match &place.fate {
        Fate::Copy(form) => pseudonym::is_at_end(form),
        _ => true,
    };
    let goes_on = ends_with_name && pseudonym::goes_on(after);
    // A pseudonym can touch the one before it, and the user sees it as that.
    if (word == start || pseudonym::is_at_end(before)) && !goes_on {
        return place;
    }
    let rest = after.trim_start_matches(fold::in_word).len();
    Place {
        range: word..text.len() - rest,
        fate: Fate::Hide(Who::New, VALUE.to_owned()),
    }
}

/// `12` in `12.05.2024` or `3,12`.
fn in_longer_number(text: &str, range: &Range<usize>) -> bool {
    let is_sign = |c: char| ".,:/-".contains(c);
    let digit = |c: char| c.is_ascii_digit();
    let value = &text[range.clone()];
    let before = text[..range.start].strip_suffix(is_sign);
    let after = text[range.end..].strip_prefix(is_sign);
    apart::is_number(value)
        && (before.is_some_and(|text| text.ends_with(digit))
            || after.is_some_and(|text| text.starts_with(digit)))
}

/// Texts to search for as they are, where no word or number goes on.
struct Keys<'k> {
    keys: HashSet<&'k str>,
    lengths: BTreeSet<usize>,
    starts: HashSet<char>,
}

impl<'k> Keys<'k> {
    fn new(keys: impl Iterator<Item = &'k str>) -> Self {
        let keys: HashSet<_> = keys.collect();
        Self {
            lengths: keys.iter().map(|key| key.len()).collect(),
            starts: keys.iter().filter_map(|key| key.chars().next()).collect(),
            keys,
        }
    }

    /// All of them, also those that lie in each other.
    fn find(&self, text: &str) -> Vec<Range<usize>> {
        let is_apart = |at: usize| apart::touch(text, at) == Touch::Apart;
        let mut found = Vec::new();
        for (at, c) in text.char_indices() {
            if !self.starts.contains(&c) || !is_apart(at) {
                continue;
            }
            for end in self.lengths.iter().map(|length| at + length) {
                let part = text.get(at..end);
                if part.is_some_and(|part| self.keys.contains(part)) && is_apart(end) {
                    found.push(at..end);
                }
            }
        }
        found
    }
}

/// Whether a value is too short for the search in free text, and still tells something. A number of
/// one or two digits without a label of its own is in every list.
pub fn is_short_secret(value: &str, label: &str, part: Part) -> bool {
    let letters: String = fold::words(value)
        .iter()
        .map(|word| word.folded.as_str())
        .collect();
    let is_plain_number = label == pseudonym::NUMBER && part == Part::Whole;
    let is_small = apart::is_number(&letters) && letters.len() < 3;
    !letters.is_empty() && crate::detect::is_too_short(&letters) && !(is_plain_number && is_small)
}
