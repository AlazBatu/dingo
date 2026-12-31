//! The last look at a copy before it is put in place. It searches every text for the letters of
//! every value in the vault, whatever stands between and around them. With the search that replaces
//! values it shares only the rules in [`apart`] and [`alias`], which say what counts as a name, so
//! that a mistake there does not repeat here.

use std::ops::Range;

use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::alias::{self, Form, Reading, Shape};
use crate::apart::{self, Touch};
use crate::fold::{self, is_silent};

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
    form: Form,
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
    /// First or last names alone, and ordinary words that are also a name.
    pub alone: u64,
}

impl Seen {
    pub fn left(&self) -> u64 {
        self.inside + self.tiny + self.unnamed + self.alone
    }
}

impl std::ops::AddAssign for Seen {
    fn add_assign(&mut self, other: Self) {
        self.leaks += other.leaks;
        self.inside += other.inside;
        self.tiny += other.tiny;
        self.unnamed += other.unnamed;
        self.alone += other.alone;
    }
}

/// One text of a copy.
pub struct Text<'a> {
    pub text: &'a str,
    pub numbers: Numbers,
}

/// Which numbers in a text can be a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Numbers {
    /// None: the rules say so for cells that are a number, and formulas count places.
    None,
    /// Only those with so many digits that they are not there by chance.
    Long,
    All,
}

/// All values, and the text that is searched now.
pub struct Search {
    /// Values that can stand inside a word, and the forms that cannot.
    sorted: [Sorted; 2],
    letters: Vec<u8>,
    /// Where the sign starts that each byte of `letters` comes from.
    places: Vec<u32>,
}

/// Values in the order of their letters. The ones that a text starts with are the last one that is
/// not after the text, or the ones that this one starts with.
struct Sorted {
    values: Vec<Value>,
    /// For each value the longest other one that it starts with.
    shorter: Vec<Option<u32>>,
    /// Where the values with the same [`start`] begin.
    first: Vec<u32>,
}

/// How many different bytes [`start`] tells apart.
const SIGNS: usize = 38;
const STARTS: usize = SIGNS * SIGNS * SIGNS * SIGNS;

/// The first four bytes as one number, in the order of the bytes. All bytes outside ASCII count as
/// one, and a missing one comes first.
fn start(letters: &[u8]) -> usize {
    let sign = |at: usize| match letters.get(at) {
        None | Some(0..b'0') => 0,
        Some(digit @ b'0'..=b'9') => usize::from(digit - b'0') + 1,
        Some(b':'..b'a') => 10,
        Some(letter @ b'a'..=b'z') => usize::from(letter - b'a') + 11,
        Some(_) => SIGNS - 1,
    };
    ((sign(0) * SIGNS + sign(1)) * SIGNS + sign(2)) * SIGNS + sign(3)
}

impl Sorted {
    fn new(mut values: Vec<Value>) -> Self {
        values.sort_unstable();
        values.dedup();
        let mut first = vec![0_u32; STARTS + 1];
        let mut shorter: Vec<Option<u32>> = Vec::with_capacity(values.len());
        for (at, value) in values.iter().enumerate() {
            first[start(&value.letters) + 1] += 1;
            let mut before = at.checked_sub(1);
            while let Some(other) = before {
                if value.letters.starts_with(&values[other].letters) {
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
            values,
            shorter,
            first,
        }
    }

    /// The values that `letters` starts with, the longest first.
    fn at_start<'a>(&'a self, letters: &'a [u8]) -> impl Iterator<Item = &'a Value> {
        let same = start(letters);
        let (from, to) = (self.first[same] as usize, self.first[same + 1] as usize);
        let group = &self.values[from..to];
        // When no value of the group fits, one with fewer letters can stand before it.
        let last = from + group.partition_point(|value| *value.letters <= *letters);
        let shorter = |at: &usize| self.shorter[*at].map(|at| at as usize);
        let values = std::iter::successors(last.checked_sub(1), shorter);
        let values = values.map(|at| &self.values[at]);
        values.filter(|value| letters.starts_with(&value.letters))
    }
}

impl Search {
    /// `values` come with their labels, and whether the user says that they are names in small
    /// letters too.
    pub fn new<'a>(values: impl Iterator<Item = (&'a str, &'a str, Care, bool)>) -> Self {
        let mut all = [Vec::new(), Vec::new()];
        for (value, label, care, small) in values {
            all[0].extend(Value::of(value, care, small));
            if care == Care::Hide {
                for form in Value::forms(value, label) {
                    all[usize::from(!form.form.shape.can_be_inside())].push(form);
                }
            }
        }
        Self {
            sorted: all.map(Sorted::new),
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
            let [inside, apart] = &self.sorted;
            // What touches a pseudonym in small letters touched the name.
            let goes_on = || {
                let before = pseudonyms.partition_point(|range| range.end < start);
                let touches = pseudonyms
                    .get(before)
                    .is_some_and(|range| range.end == start);
                touches && text.text[start..].starts_with(char::is_lowercase)
            };
            let is_apart = apart::touch(text.text, start) == Touch::Apart && !goes_on();
            let forms = is_apart.then(|| apart.at_start(rest));
            let mut worst = Seen::default();
            let mut end = start;
            for value in inside.at_start(rest).chain(forms.into_iter().flatten()) {
                let last = self.places[at + value.letters.len() - 1] as usize;
                let last = last + text.text[last..].chars().next().map_or(0, char::len_utf8);
                if value.form.shape == Shape::Core
                    && (!value.long || value.form.ordinary)
                    && !is_apart
                {
                    continue;
                }
                let found = value.at(text, start..last, is_apart);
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
                let others = worst.inside + worst.tiny;
                seen.unnamed += u64::from(others == 0 && worst.unnamed > 0);
                seen.alone += u64::from(others + worst.unnamed == 0);
            }
        }
        seen
    }

    /// Whether `text` is a value and nothing else.
    pub fn is_value(&self, text: &str) -> bool {
        let letters = letters_of(text);
        let mut values = self.sorted[0].at_start(letters.as_bytes());
        let is_whole = |value: &Value| value.letters.len() == letters.len() && !value.tiny;
        values.any(|value| value.care == Care::Hide && !value.form.soft && is_whole(value))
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

fn letters_of(text: &str) -> String {
    let mut all = String::new();
    text.chars()
        .for_each(|c| letters(c, |letter| all.push(letter)));
    all
}

/// The Latin letter that a letter of another alphabet looks like, or that the Turkish one became
/// where its code page was read as the Western one: `Karataþ`, `Yýlmaz`.
fn look_alike(c: char) -> char {
    match c {
        'ı' | 'ý' | 'Ý' | 'і' | 'І' | 'Ι' | 'ι' | 'ӏ' | 'Ӏ' => 'i',
        'þ' | 'Þ' | 'ѕ' | 'Ѕ' => 's',
        'ð' | 'Ð' | 'ɡ' => 'g',
        'а' | 'А' | 'Α' | 'α' => 'a',
        'В' | 'в' | 'Β' | 'β' => 'b',
        'с' | 'С' | 'ϲ' => 'c',
        'ԁ' | 'đ' | 'Đ' => 'd',
        'е' | 'Е' | 'Ε' | 'ε' => 'e',
        'Н' | 'һ' | 'Һ' | 'Η' | 'ħ' => 'h',
        'ј' | 'Ј' => 'j',
        'к' | 'К' | 'Κ' | 'κ' => 'k',
        'ł' | 'Ł' => 'l',
        'м' | 'М' | 'Μ' => 'm',
        'Ν' | 'η' => 'n',
        'о' | 'О' | 'Ο' | 'ο' | 'ø' | 'Ø' | 'ө' => 'o',
        'р' | 'Р' | 'Ρ' | 'ρ' => 'p',
        'ԛ' => 'q',
        'т' | 'Т' | 'Τ' | 'τ' => 't',
        'υ' | 'μ' => 'u',
        'ν' => 'v',
        'ԝ' => 'w',
        'х' | 'Х' | 'Χ' | 'χ' => 'x',
        'у' | 'У' | 'ү' | 'Ү' | 'Υ' | 'γ' => 'y',
        'Ζ' | 'ζ' => 'z',
        c => c,
    }
}

/// The letters and digits in `c`, without accents, capitals and other looks: also of wide letters,
/// of `ﬁ` and of letters of other alphabets that nobody can tell from Latin ones.
fn letters(c: char, mut take: impl FnMut(char)) {
    if c.is_ascii() {
        if c.is_ascii_alphanumeric() {
            take(c.to_ascii_lowercase());
        }
        return;
    }
    let c = look_alike(c);
    let parts = DecomposingNormalizerBorrowed::new_nfkd().normalize_iter(std::iter::once(c));
    for letter in parts.map(look_alike).flat_map(char::to_lowercase) {
        if letter.is_alphanumeric() && !is_silent(letter) {
            take(letter);
        }
    }
}

impl Value {
    /// The value, and how it is written before a vowel.
    fn of(value: &str, care: Care, small: bool) -> Vec<Self> {
        let plain = letters_of(value);
        let count = plain.chars().count();
        let number = apart::is_number(&plain);
        let (least, tiny) = if number { (3, 5) } else { (2, 3) };
        if count < least || care == Care::Count && count < tiny {
            return Vec::new();
        }
        let form = Form {
            small,
            ..Form::whole(value)
        };
        let new = |letters: String, soft| Self {
            form: Form { soft, ..form },
            long: apart::is_long(&letters),
            letters: letters.into_bytes(),
            care,
            number,
            tiny: count < tiny,
        };
        let mut values = Vec::new();
        if count >= tiny {
            let last = value.split(|c: char| !fold::in_word(c));
            let last = last.map(letters_of).rfind(|word| !word.is_empty());
            let last = last.unwrap_or_default();
            let mut soft = alias::before_vowel(&plain, &last);
            // The list of such words has gaps, and in a long value no other word looks like this.
            soft.extend(alias::drop_vowel(&plain).filter(|letters| apart::is_long(letters)));
            values.extend(soft.into_iter().map(|soft| new(soft, true)));
        }
        values.push(new(plain, false));
        values
    }

    /// The other ways to write a person or a company.
    fn forms(value: &str, label: &str) -> impl Iterator<Item = Self> {
        let forms = alias::forms(value, label).into_iter();
        forms.map(|(letters, form)| Self {
            long: apart::is_long(&letters),
            letters: letters.into_bytes(),
            form,
            care: Care::Hide,
            number: false,
            tiny: false,
        })
    }

    /// What it means that all letters of the value stand at `range`. `starts` tells whether no word
    /// goes on there.
    fn at(&self, text: &Text<'_>, range: Range<usize>, starts: bool) -> Seen {
        let whole = text.text;
        let mut seen = Seen::default();
        if self.form.soft {
            let next = whole[range.end..].chars().find(|c| !is_silent(*c));
            let mut vowel = false;
            if let Some(next) = next {
                letters(next, |letter| vowel |= "aeiou".contains(letter));
            }
            if !vowel {
                return seen;
            }
        }
        if !self.form.shape.is_all() {
            match alias::read(self.form, whole, range) {
                Reading::Hide => seen.leaks = 1,
                Reading::Near | Reading::Count => seen.alone = 1,
                Reading::No => {}
            }
            return seen;
        }
        let is_shown = match text.numbers {
            Numbers::None => true,
            Numbers::Long => !self.long,
            Numbers::All => !self.long && !is_one_number(&whole[range.clone()]),
        };
        if self.number && is_shown {
            return seen;
        }
        let end = apart::touch(whole, range.end);
        let start = match apart::touch(whole, range.start) {
            // `ı Kaya` is no `I. Kaya` in `Kişi_014ı Kaya`.
            Touch::Apart if !starts => Touch::Word,
            touch => touch,
        };
        let touches = [start, end];
        let is_apart = touches == [Touch::Apart; 2];
        // `Depo 1` in `Depo 12` and 45000 in 145000 are other numbers.
        let is_other = touches.contains(&Touch::Number) || self.number;
        let is_ordinary = || alias::is_ordinary(self.form, whole, range.clone());
        let place = match self.care {
            _ if !self.long && !is_apart && (is_other || self.tiny) => return seen,
            Care::Count if self.long || is_apart => &mut seen.unnamed,
            Care::Count => return seen,
            Care::Hide if (self.long || is_apart) && is_ordinary() => &mut seen.alone,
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
