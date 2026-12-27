//! The last look at a copy before it is put in place. It searches every text for the letters of
//! every value in the vault, whatever stands between and around them. It shares only the rule in
//! [`apart`] with the search that replaces values, so that a mistake there does not repeat here.

use std::ops::Range;

use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::apart::{self, Touch};
use crate::fold::is_silent;

/// Why a value is searched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Care {
    /// A single word that no rule named, such as "Evet". It is only counted.
    Count,
    /// It must not be in a copy.
    Hide,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Value {
    letters: Vec<u8>,
    /// The last letter is soft, which only counts before a vowel.
    soft: bool,
    care: Care,
    number: bool,
    long: bool,
    /// Too short to be replaced in text.
    tiny: bool,
}

/// What a text has. Nothing in it says which value it was.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// Values that must not be there.
    pub leaks: u64,
    /// Places where a short value can be a part of another word.
    pub inside: u64,
    /// Places with a value that is too short to be replaced.
    pub tiny: u64,
    /// Places with a word that no rule named.
    pub unnamed: u64,
}

impl Seen {
    pub fn left(&self) -> u64 {
        self.inside + self.tiny + self.unnamed
    }
}

impl std::ops::AddAssign for Seen {
    fn add_assign(&mut self, other: Self) {
        self.leaks += other.leaks;
        self.inside += other.inside;
        self.tiny += other.tiny;
        self.unnamed += other.unnamed;
    }
}

/// One text of a copy.
pub struct Text<'a> {
    pub text: &'a str,
    /// Whether numbers in it can be a value. The rules say so for cells that are a number.
    pub numbers: bool,
}

/// All values in the order of their letters. The ones that a text starts with are the last one that
/// is not after the text, or the ones that this one starts with.
pub struct Search {
    values: Vec<Value>,
    /// For each value the longest other one that it starts with.
    shorter: Vec<Option<u32>>,
    /// Where the values with the same first two bytes start.
    first: Vec<u32>,
    letters: Vec<u8>,
    /// Where the sign starts that each byte of `letters` comes from.
    places: Vec<u32>,
}

fn two(letters: &[u8]) -> usize {
    usize::from(letters[0]) << 8 | usize::from(letters[1])
}

impl Search {
    pub fn new<'a>(values: impl Iterator<Item = (&'a str, Care)>) -> Self {
        let mut all: Vec<Value> = values
            .flat_map(|(value, care)| Value::of(value, care))
            .collect();
        all.sort_unstable();
        let mut first = vec![0_u32; (1 << 16) + 1];
        let mut shorter: Vec<Option<u32>> = Vec::with_capacity(all.len());
        for (at, value) in all.iter().enumerate() {
            first[two(&value.letters) + 1] += 1;
            let mut before = at.checked_sub(1);
            while let Some(other) = before {
                if value.letters.starts_with(&all[other].letters) {
                    break;
                }
                before = shorter[other].map(|at| at as usize);
            }
            shorter.push(before.map(|at| at as u32));
        }
        for at in 1..first.len() {
            first[at] += first[at - 1];
        }
        Self {
            values: all,
            shorter,
            first,
            letters: Vec::new(),
            places: Vec::new(),
        }
    }

    /// Looks through `text`. What is in `pseudonyms` is no value, and no value goes across it.
    pub fn look(&mut self, text: &Text<'_>, pseudonyms: &[Range<usize>]) -> Seen {
        self.read(text.text, pseudonyms);
        let mut seen = Seen::default();
        let mut counted = 0;
        for at in 0..self.letters.len().saturating_sub(1) {
            let start = self.places[at] as usize;
            if at > 0 && self.places[at - 1] as usize == start {
                continue;
            }
            let rest = &self.letters[at..];
            let two = two(rest);
            let (from, to) = (self.first[two] as usize, self.first[two + 1] as usize);
            let group = &self.values[from..to];
            let mut next =
                (from + group.partition_point(|value| *value.letters <= *rest)).checked_sub(1);
            let mut worst = Seen::default();
            let mut end = start;
            while let Some(index) = next.filter(|index| *index >= from) {
                let value = &self.values[index];
                next = self.shorter[index].map(|index| index as usize);
                if !rest.starts_with(&value.letters) {
                    continue;
                }
                let last = self.places[at + value.letters.len() - 1] as usize;
                let last = last + text.text[last..].chars().next().map_or(0, char::len_utf8);
                let found = value.at(text, start..last);
                if found != Seen::default() {
                    worst += found;
                    end = end.max(last);
                }
            }
            if worst.leaks > 0 {
                seen.leaks += 1;
            }
            // Several short values in one place are one place to look at.
            if worst.left() > 0 && start >= counted {
                counted = end;
                seen.inside += worst.inside.min(1);
                seen.tiny += u64::from(worst.inside == 0 && worst.tiny > 0);
                seen.unnamed += u64::from(worst.inside + worst.tiny == 0);
            }
        }
        seen
    }

    fn read(&mut self, text: &str, pseudonyms: &[Range<usize>]) {
        self.letters.clear();
        self.places.clear();
        let mut pseudonyms = pseudonyms.iter().peekable();
        for (at, c) in text.char_indices() {
            while pseudonyms.next_if(|range| range.end <= at).is_some() {}
            if pseudonyms.peek().is_some_and(|range| range.contains(&at)) {
                // No value has this byte.
                if self.letters.last() != Some(&0) {
                    self.letters.push(0);
                    self.places.push(at as u32);
                }
                continue;
            }
            letters(c, |letter| {
                let from = self.letters.len();
                self.letters.resize(from + letter.len_utf8(), 0);
                letter.encode_utf8(&mut self.letters[from..]);
                self.places.resize(self.letters.len(), at as u32);
            });
        }
    }
}

/// The letters and digits in `c`, without accents, capitals and other looks: also of wide letters
/// and of `ﬁ`.
fn letters(c: char, mut take: impl FnMut(char)) {
    if c.is_ascii() {
        if c.is_ascii_alphanumeric() {
            take(c.to_ascii_lowercase());
        }
        return;
    }
    let parts = DecomposingNormalizerBorrowed::new_nfkd().normalize_iter(std::iter::once(c));
    for letter in parts.flat_map(char::to_lowercase) {
        match letter {
            'ı' => take('i'),
            letter if letter.is_alphanumeric() && !is_silent(letter) => take(letter),
            _ => {}
        }
    }
}

impl Value {
    /// The value, and how it is written before a vowel.
    fn of(value: &str, care: Care) -> Vec<Self> {
        let mut plain = String::new();
        value
            .chars()
            .for_each(|c| letters(c, |letter| plain.push(letter)));
        let count = plain.chars().count();
        let number = apart::is_number(&plain);
        let (least, tiny) = if number { (3, 5) } else { (2, 3) };
        if count < least || care == Care::Count && count < tiny {
            return Vec::new();
        }
        let new = |letters: String, soft| Self {
            long: apart::is_long(&letters),
            letters: letters.into_bytes(),
            soft,
            care,
            number,
            tiny: count < tiny,
        };
        let mut values = Vec::new();
        if count >= tiny {
            let hard_and_soft = [('k', 'g'), ('p', 'b'), ('t', 'd')];
            let soft = hard_and_soft.iter().find_map(|(hard, soft)| {
                let start = plain.strip_suffix(*hard)?;
                Some(format!("{start}{soft}"))
            });
            values.extend(soft.map(|soft| new(soft, true)));
        }
        values.push(new(plain, false));
        values
    }

    /// What it means that all letters of the value stand at `range`.
    fn at(&self, text: &Text<'_>, range: Range<usize>) -> Seen {
        let whole = text.text;
        let mut seen = Seen::default();
        if self.number && (!text.numbers || !self.long && !is_one_number(&whole[range.clone()])) {
            return seen;
        }
        let end = apart::touch(whole, range.end);
        if self.soft {
            let next = whole[range.end..].chars().find(|c| !is_silent(*c));
            let mut vowel = false;
            if let Some(next) = next {
                letters(next, |letter| vowel |= "aeiou".contains(letter));
            }
            if !vowel {
                return seen;
            }
        }
        let touches = [apart::touch(whole, range.start), end];
        let is_apart = touches == [Touch::Apart; 2];
        // `Depo 1` in `Depo 12` and 45000 in 145000 are other numbers.
        let is_other = touches.contains(&Touch::Number) || self.number;
        let place = match self.care {
            _ if !self.long && !is_apart && (is_other || self.tiny) => return seen,
            Care::Count if self.long || is_apart => &mut seen.unnamed,
            Care::Count => return seen,
            Care::Hide if self.tiny => &mut seen.tiny,
            Care::Hide if self.long || is_apart => &mut seen.leaks,
            Care::Hide => &mut seen.inside,
        };
        *place = 1;
        seen
    }
}

fn is_one_number(part: &str) -> bool {
    part.split(|c: char| c.is_numeric())
        .all(apart::joins_digits)
}
