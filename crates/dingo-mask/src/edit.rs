//! What the hidden values become in a file of the copy that the user has changed by hand.
//!
//! The search for names forgives too much to be used here alone: it leaves `LG` and `42` open, as
//! they would be found everywhere. But in this file the agent has `Firma_072` for one of them, and
//! the user, who sees `LG`, does not know that. So the file as it was says what each value is.
//!
//! A text that stands for one pseudonym in the file keeps it wherever it is now. One that is hidden
//! at one place and open at another, or has two pseudonyms, is read from its line. It only stays
//! open in a line that nobody has touched: what is left of a line can look like an open one. When
//! no line tells it, the edit is [`Fate::Unclear`], and nothing of it may be written.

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

/// A text of the file that is hidden somewhere in it.
#[derive(Default)]
struct Known<'a> {
    /// What the copy has for it.
    forms: BTreeSet<&'a str>,
    /// Where it starts in what the user saw, with what the copy has there.
    at: BTreeSet<(usize, &'a str)>,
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
        let mut hidden: HashMap<&str, Known<'_>> = HashMap::new();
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

        let lines = Pair::of(&self.shown, text);
        let mut places: Vec<Place> = Vec::new();
        let mut end = 0;
        for range in found {
            if range.start < end {
                continue;
            }
            let value = &text[range.clone()];
            let fate = if let Some(known) = hidden.get(value) {
                let form = match known.forms.len() {
                    1 => known.forms.first().copied(),
                    _ => (self.read_line(&lines, range.clone(), known))
                        .or_else(|| only_name(value, &known.forms)),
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
    fn keep<'s>(&'s self, hidden: &mut HashMap<&'s str, Known<'a>>, range: Range<usize>) {
        if let Some(form) = self.form(range.clone()) {
            let known = hidden.entry(&self.shown[range.clone()]).or_default();
            known.forms.insert(form);
            known.at.insert((range.start, form));
        }
    }

    /// What the copy has for the value at `range` of the new text, as far as its line tells it.
    ///
    /// Only a line that stands where it was says that the value was open. One that was moved, copied
    /// or changed can be what is left of another line, so it only says which pseudonym it is.
    fn read_line(
        &self,
        lines: &Pair<'_>,
        range: Range<usize>,
        known: &Known<'a>,
    ) -> Option<&'a str> {
        let Pair { old, new, .. } = lines;
        let value = &new.text[range.clone()];
        let line = new.at(range.start);
        let column = range.start - new.starts[line];
        // All values in the lines that are gone and for which the copy has something else.
        let lost = |form: &'a str| {
            let others = known.at.iter().filter(move |(_, other)| *other != form);
            others.filter_map(|(at, _)| {
                let line = old.at(*at);
                let text = old.lines[line];
                let is_lost = new.count(text) < old.count(text);
                is_lost.then(|| (&text[..at - old.starts[line]], old.after(at + value.len())))
            })
        };
        let before = &new.text[new.starts[line]..range.start];
        let after = new.after(range.end);
        let is_rest = |(old_before, old_after): (&str, &str)| {
            is_left_of(before, old_before) && is_left_of(after, old_after)
        };
        let form_in = |line: usize| {
            let at = old.starts[line] + column;
            let mut here = known.at.range((at, "")..).take_while(|(it, _)| *it == at);
            here.next().map(|(_, form)| *form)
        };

        match lines.place(line) {
            Some(Stays::Untouched(line)) => {
                return form_in(line).filter(|form| !lost(form).any(is_rest));
            }
            Some(Stays::Between(line)) => {
                let form = form_in(line).filter(|form| lost(form).next().is_none());
                if form.is_some() {
                    return form;
                }
            }
            None => {}
        }

        let forms: BTreeSet<_> = match old.same.get(new.lines[line]) {
            Some(same) => same.iter().map(|line| form_in(*line)).collect(),
            None if !before.contains(char::is_alphanumeric) => return None,
            None => {
                // Changed after the value. A line with several of them can have lost one.
                let start = &new.text[new.starts[line]..range.end];
                let like = known.at.iter().filter(|(at, _)| {
                    let line = old.at(*at);
                    old.lines[line].starts_with(start)
                });
                like.map(|(_, form)| Some(*form)).collect()
            }
        };
        let form = forms.first().copied().flatten()?;
        (forms.len() == 1 && form != value && !lost(form).any(is_rest)).then_some(form)
    }
}

/// A name with one pseudonym is the same one also where it was left open. A number is not.
fn only_name<'a>(value: &str, forms: &BTreeSet<&'a str>) -> Option<&'a str> {
    let mut hidden = forms.iter().filter(|form| **form != value);
    let one = hidden.next().filter(|_| hidden.next().is_none());
    one.copied().filter(|_| value.contains(char::is_alphabetic))
}

/// Whether nothing but deleting makes `rest` out of `text`.
fn is_left_of(rest: &str, text: &str) -> bool {
    let mut signs = text.chars();
    rest.chars().all(|sign| signs.any(|other| other == sign))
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

struct Lines<'t> {
    text: &'t str,
    lines: Vec<&'t str>,
    starts: Vec<usize>,
    /// Where each line stands.
    same: HashMap<&'t str, Vec<usize>>,
}

impl<'t> Lines<'t> {
    fn of(text: &'t str) -> Self {
        let lines: Vec<_> = text.split('\n').collect();
        let mut starts = Vec::with_capacity(lines.len());
        let mut same: HashMap<_, Vec<_>> = HashMap::new();
        let mut start = 0;
        for (at, line) in lines.iter().enumerate() {
            starts.push(start);
            start += line.len() + 1;
            same.entry(*line).or_default().push(at);
        }
        Self {
            text,
            lines,
            starts,
            same,
        }
    }

    fn count(&self, line: &str) -> usize {
        self.same.get(line).map_or(0, Vec::len)
    }

    /// The place of a line that is there once.
    fn only(&self, line: &str) -> Option<usize> {
        let [one] = self.same.get(line)?[..] else {
            return None;
        };
        Some(one)
    }

    /// The line with this place.
    fn at(&self, place: usize) -> usize {
        self.starts.partition_point(|start| *start <= place) - 1
    }

    /// The rest of the line with this place.
    fn after(&self, place: usize) -> &'t str {
        let rest = &self.text[place..];
        rest.split('\n').next().unwrap_or(rest)
    }
}

/// How surely a line stands where it was, with its number in the old text.
#[derive(Clone, Copy)]
enum Stays {
    /// Everything before it or everything after it is as it was.
    Untouched(usize),
    /// Something changed on both sides, but no line went past it.
    Between(usize),
}

/// The lines before and after the edit.
struct Pair<'t> {
    old: Lines<'t>,
    new: Lines<'t>,
    /// Lines at the start and at the end that are the same, and that are the same ones however the
    /// edit was made.
    first: usize,
    last: usize,
    /// For each new line the old one that it is, when both are there once and in the same order as
    /// all others.
    between: Vec<Option<usize>>,
}

impl<'t> Pair<'t> {
    fn of(old: &'t str, new: &'t str) -> Self {
        let (old, new) = (Lines::of(old), Lines::of(new));
        let pairs = || old.lines.iter().zip(&new.lines);
        let first = pairs().take_while(|(old, new)| old == new).count();
        let ends = old.lines.iter().rev().zip(new.lines.iter().rev());
        let last = ends.take_while(|(old, new)| old == new).count();
        // In `a a` out of `a a a` nobody knows which one is gone.
        let least = old.lines.len().min(new.lines.len());
        let (first, last) = (first.min(least - last), last.min(least - first));

        let once = |line: &&str| old.only(line).filter(|_| new.count(line) == 1);
        let mut between: Vec<_> = new.lines.iter().map(once).collect();
        let mut next = vec![usize::MAX; between.len() + 1];
        for at in (0..between.len()).rev() {
            next[at] = next[at + 1].min(between[at].unwrap_or(usize::MAX));
        }
        let mut most = None;
        for (at, place) in between.iter_mut().enumerate() {
            let Some(old) = *place else { continue };
            if most.is_some_and(|most| most > old) || next[at + 1] < old {
                *place = None;
            }
            most = most.max(Some(old));
        }
        Self {
            old,
            new,
            first,
            last,
            between,
        }
    }

    fn place(&self, line: usize) -> Option<Stays> {
        let from_end = self.new.lines.len() - line;
        if line < self.first {
            Some(Stays::Untouched(line))
        } else if from_end <= self.last {
            Some(Stays::Untouched(self.old.lines.len() - from_end))
        } else {
            self.between[line].map(Stays::Between)
        }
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
