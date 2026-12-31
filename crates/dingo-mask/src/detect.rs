//! Finds real values in free text: first those that the vault knows, then patterns.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::alias::{self, Form, Legal, Reading, Shape};
use crate::apart::{self, Touch};
use crate::fold;
use crate::pseudonym::{self, Part, EMAIL, IBAN, PERSON, PHONE, TCKN};
use crate::whose::{self, Fit, Fits, Near, Question};

/// Which value a part of a text is. Numbers are places in the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// One of its own, or a spelling that the vault finds.
    New,
    Known(u32, Part),
    /// Several values are written like this.
    Unclear(Part),
}

/// A part of a text that must not stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub label: String,
    pub who: Who,
}

struct Value {
    label: String,
    /// The place in the vault, unless it is a number: 450.00 and 45.000 have the same digits.
    at: Option<u32>,
    key: String,
    /// What stands before the first letter and after the last, such as the last point of `A.Ş.`
    before: String,
    after: String,
    number: bool,
    legal: Option<Legal>,
    /// Several values are written like this.
    unclear: bool,
}

/// The values that can be written with the letters of a node, by their places in [`Finder`].
struct Known {
    form: Form,
    long: bool,
    values: Vec<u32>,
}

/// The values that start with the same letters.
#[derive(Default)]
struct Node {
    next: Vec<(char, u32)>,
    known: Vec<Known>,
}

/// The values of a vault as a tree of their letters, ready for a search that forgives capitals,
/// accents, signs and Turkish endings, and knows the short forms of names.
pub struct Finder {
    /// The first node is the start of all values that can stand inside a word, the second one the
    /// start of the forms that cannot.
    nodes: Vec<Node>,
    values: Vec<Value>,
}

/// A place with the letters of a value that has to go there. It does not say whose they are: that
/// is what [`Finder::whose`] tells.
struct Match<'a> {
    range: Range<usize>,
    /// Where the last letter of the name ends.
    last: usize,
    /// Whether the rest of its word belongs to it.
    more: bool,
    known: &'a Known,
    /// It has to go also when the whole name is not near.
    certain: bool,
    /// A title such as `Hanım` stands beside it, so it is no company.
    has_title: bool,
}

impl Default for Finder {
    fn default() -> Self {
        Self {
            nodes: vec![Node::default(), Node::default()],
            values: Vec::new(),
        }
    }
}

impl Finder {
    /// Adds a short form that stands in a table, of the value at `at` or of nobody for sure.
    pub fn add_cell(&mut self, text: &str, label: &str, at: u32, small: bool, unclear: bool) {
        let index = self.values.len();
        // It has the words of the value, but none of its forms.
        if self.add_whole(text, label, at, Shape::Cell, small) {
            self.values[index].unclear = unclear;
        }
    }

    /// Whether the value can be searched for. A short one would be found everywhere.
    pub fn add(&mut self, value: &str, label: &str, at: u32, small: bool) -> bool {
        let index = self.values.len() as u32;
        let is_found = self.add_whole(value, label, at, Shape::Whole, small);
        if self.values.len() > index as usize {
            for (letters, form) in alias::forms(value, label) {
                self.known(&letters, form, index);
            }
        }
        is_found
    }

    fn add_whole(&mut self, value: &str, label: &str, at: u32, shape: Shape, small: bool) -> bool {
        let words = fold::words(value);
        let letters: String = words.iter().map(|word| word.folded.as_str()).collect();
        let (Some(first), Some(last)) = (words.first(), words.last()) else {
            return false;
        };
        let number = apart::is_number(&letters);
        let is_short = is_too_short(&letters);
        let index = self.values.len() as u32;
        self.values.push(Value {
            label: label.to_owned(),
            at: (!number).then_some(at),
            key: alias::identity_key(value, label),
            before: value[..first.range.start].to_owned(),
            after: value[last.range.end..].to_owned(),
            number,
            legal: alias::company(value).map(|(_, legal)| legal),
            unclear: false,
        });
        if !is_short {
            let form = Form {
                shape,
                small,
                ..Form::whole(value)
            };
            self.known(&letters, form, index);
            for letters in alias::before_vowel(&letters, &last.folded) {
                self.known(&letters, Form { soft: true, ..form }, index);
            }
        }
        !is_short
    }

    fn known(&mut self, letters: &str, form: Form, value: u32) {
        let mut at = usize::from(!form.shape.can_be_inside());
        for letter in letters.chars() {
            at = self.child(at, letter).unwrap_or_else(|| {
                let new = self.nodes.len();
                self.nodes.push(Node::default());
                self.nodes[at].next.push((letter, new as u32));
                new
            });
        }
        let known = &mut self.nodes[at].known;
        match known
            .iter_mut()
            .find(|known| known.form.shape == form.shape && known.form.soft == form.soft)
        {
            Some(known) => {
                // Two values that differ in accents only: neither may hide behind the other.
                known.form.ordinary &= form.ordinary;
                known.form.accents &= form.accents;
                known.form.small |= form.small;
                known.form.single &= form.single;
                known.values.push(value);
            }
            None => known.push(Known {
                form,
                long: apart::is_long(letters),
                values: vec![value],
            }),
        }
    }

    fn child(&self, at: usize, letter: char) -> Option<usize> {
        let mut next = self.nodes[at].next.iter();
        next.find(|(other, _)| *other == letter)
            .map(|(_, at)| *at as usize)
    }

    /// Parts of `text` that are a known value, in order and without overlap. A part takes in the
    /// letters that touch the value, but not a Turkish ending. A name that only counts near the
    /// whole one is looked up in its paragraph, in `near` and in the rest of the text.
    pub fn find(&self, text: &str, near: &Near) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        let mut end = 0;
        // What touches a value is only added when all are found: in `AliAyşe Yılmaz` it is a name.
        let mut touching = Vec::new();
        let mut questions: Vec<Question<'_>> = Vec::new();
        for (at, c) in text.char_indices() {
            if at < end || !c.is_alphanumeric() {
                continue;
            }
            let is_apart = || apart::touch(text, at) == Touch::Apart;
            let (hide, near) = self.starting(text, at, &is_apart);
            if let Some(found) = hide {
                end = found.range.end;
                touching.push(found.more);
                let fits = self.whose(text, at, &found);
                let who = self.for_sure(&found, &fits);
                spans.push(Span {
                    range: found.range.clone(),
                    label: self.values[found.known.values[0] as usize].label.clone(),
                    who: who.unwrap_or(Who::Unclear(found.known.form.shape.part())),
                });
                if who.is_none() {
                    let span = Some(spans.len() - 1);
                    questions.push(Question {
                        range: found.range,
                        form: found.known.form,
                        fits,
                        span,
                    });
                }
            }
            // `Can Deniz` can be the first names of somebody, although `Can` is a company.
            for found in near.into_iter().filter(|near| near.range.end > end) {
                let fits = self.whose(text, at, &found);
                let span = None;
                questions.push(Question {
                    range: found.range,
                    form: found.known.form,
                    fits,
                    span,
                });
            }
        }
        for at in 0..spans.len() {
            let next = spans.get(at + 1);
            let next = next.map_or(text.len(), |next| next.range.start);
            let end = spans[at].range.end;
            if touching[at] && next > end {
                spans[at].range.end = end + run(&text[end..next], fold::in_word);
            }
        }
        whose::answer(text, &questions, spans, near)
    }

    /// Everybody one of whose forms has the letters that `found` has from `start` on. No form is
    /// left out, whatever [`alias::read`] says about it here: a rule that keeps a form from being
    /// hidden must not decide between two people.
    fn whose<'a>(&'a self, text: &str, start: usize, found: &Match<'_>) -> Fits<'a> {
        let mut fits: Vec<Fit<'a>> = Vec::new();
        // The places in `fits` of those that can be there as a table has them.
        let mut whole: Vec<(usize, &Value, bool)> = Vec::new();
        let mut or_a_stranger = false;
        let mut add = |known: &Known, legal: Option<Legal>| {
            for value in known.values.iter().map(|at| &self.values[*at as usize]) {
                let is_other = found.has_title && value.label != PERSON;
                let is_kind = legal.is_none_or(|legal| value.fits(legal));
                let Some(at) = value.at.filter(|_| !value.unclear && !is_other && is_kind) else {
                    continue;
                };
                let shape = known.form.shape;
                let is_all = shape == Shape::Whole || legal.is_some();
                let fit = Fit {
                    at,
                    label: &value.label,
                    shape,
                    part: if is_all { Part::Whole } else { shape.part() },
                    exact: false,
                };
                // One value can be there in several spellings.
                let place = match fits.iter().position(|fit| fit.at == at) {
                    Some(place) => {
                        if fit.shape < fits[place].shape {
                            fits[place] = fit;
                        }
                        place
                    }
                    None => {
                        fits.push(fit);
                        fits.len() - 1
                    }
                };
                if is_all {
                    whole.push((place, value, known.form.soft));
                }
            }
        };
        for root in [0, 1] {
            self.walk(root, text, start, |end, node| {
                if end == found.last {
                    let rest = apart::rest_of_word(text, end + run(&text[end..], fold::is_silent));
                    let known = node.known.iter();
                    let known = known.filter(|known| !known.form.soft || before_vowel(rest));
                    for known in known {
                        if known.form.shape == Shape::Prefix && ending(text, end).is_some() {
                            or_a_stranger = true;
                        }
                        add(known, None);
                    }
                    return false;
                }
                let is_core = |known: &&Known| known.form.shape == Shape::Core && !known.form.soft;
                if let Some(known) = node.known.iter().find(is_core) {
                    let legal =
                        ending(text, end).filter(|(end, _)| last_letter(text, *end) == found.last);
                    if let Some((_, legal)) = legal {
                        let mut values = known.values.iter().map(|at| &self.values[*at as usize]);
                        or_a_stranger = !values.any(|value| value.fits(legal));
                        add(known, Some(legal));
                    }
                }
                end < found.last
            });
        }
        if fits.len() < 2 {
            return Fits {
                all: fits,
                or_a_stranger,
            };
        }
        // `Aras, Ali` and `Aras A. S.` are people first, although `Aras Ali` and `Aras A.Ş.` are
        // companies that a table has.
        let written = &text[start..found.last];
        let has_comma = written.contains(',') && fits.iter().any(|fit| fit.label == PERSON);
        let has_initials =
            !written.contains(['ş', 'Ş']) && fits.iter().any(|fit| fit.shape == Shape::Initials);
        for (place, value, soft) in whole {
            let can_be = value.label == PERSON || !(has_comma || has_initials);
            fits[place].exact |= can_be && value.is_written(written, soft);
        }
        Fits {
            all: fits,
            or_a_stranger,
        }
    }

    /// Who it is without a look at the names around it, if that is clear.
    fn for_sure(&self, found: &Match<'_>, fits: &Fits<'_>) -> Option<Who> {
        if self.values[found.known.values[0] as usize].number {
            return Some(Who::New);
        }
        let known = |fit: &Fit<'_>| Some(Who::Known(fit.at, fit.part));
        match &fits.all[..] {
            _ if fits.or_a_stranger => None,
            // `Karataş Hanım` can be somebody whom the vault does not know.
            [one] if one.is_one_name() => None,
            [one] => known(one),
            _ => {
                let mut exact = fits.all.iter().filter(|fit| fit.exact);
                let one = exact.next().filter(|_| exact.next().is_none());
                one.and_then(known)
            }
        }
    }

    /// Everybody whose short form a cell with `text` can be, in a column with this label.
    pub fn whose_cell(&self, text: &str, label: &str) -> Vec<(u32, Part)> {
        let mut fits: Vec<(u32, Part)> = Vec::new();
        let last = last_letter(text, text.len());
        let start = text.find(char::is_alphanumeric).unwrap_or(last);
        for root in [0, 1] {
            self.walk(root, text, start, |end, node| {
                let known = node.known.iter().filter(|known| {
                    end == last
                        && !known.form.soft
                        && !matches!(known.form.shape, Shape::Whole | Shape::Prefix)
                });
                for known in known {
                    let values = known.values.iter().map(|at| &self.values[*at as usize]);
                    let values = values.filter(|value| value.label == label);
                    for at in values.filter_map(|value| value.at) {
                        if !fits.iter().any(|(other, _)| *other == at) {
                            fits.push((at, known.form.shape.part()));
                        }
                    }
                }
                end < last
            });
        }
        fits
    }

    /// The longest value whose first letter is at `start` and that has to go, and those that only
    /// have to go near the whole name, the longest first.
    fn starting(
        &self,
        text: &str,
        start: usize,
        is_apart: &dyn Fn() -> bool,
    ) -> (Option<Match<'_>>, Vec<Match<'_>>) {
        self.starting_with(text, start, is_apart, true)
    }

    fn starting_with(
        &self,
        text: &str,
        start: usize,
        is_apart: &dyn Fn() -> bool,
        allow_prefix: bool,
    ) -> (Option<Match<'_>>, Vec<Match<'_>>) {
        let mut all = Vec::new();
        self.follow(0, text, start, is_apart, &mut all);
        if is_apart() {
            self.follow(1, text, start, is_apart, &mut all);
        }
        let title = all.iter().find(|found: &&Match<'_>| {
            found.certain && matches!(found.known.form.shape, Shape::First | Shape::Last)
        });
        let title = title.map(|found| found.last);
        for found in &mut all {
            found.has_title = title == Some(found.last);
        }
        all.sort_by_key(|found| (std::cmp::Reverse(found.range.end), found.known.form));
        let hide = all.iter().position(|found| {
            if !found.certain {
                return false;
            }
            if found.known.form.shape == Shape::Prefix {
                return allow_prefix && !self.covers_start(text, found);
            }
            true
        });
        let hide = hide.map(|at| all.remove(at));
        all.retain(|found| !found.certain);
        all.dedup_by_key(|found| found.range.end);
        (hide, all)
    }

    /// Whether a company prefix spans over the start of a later non-prefix match that goes past it.
    fn covers_start(&self, text: &str, found: &Match<'_>) -> bool {
        text[found.range.clone()]
            .char_indices()
            .skip(1)
            .any(|(offset, c)| {
                if !c.is_alphanumeric() {
                    return false;
                }
                let at = found.range.start + offset;
                let is_apart = || apart::touch(text, at) == Touch::Apart;
                let (Some(later), _) = self.starting_with(text, at, &is_apart, false) else {
                    return false;
                };
                later.range.end > found.range.end
            })
    }

    /// Goes along the letters of `text` from `start` as long as a value goes on with them and
    /// `take` wants more. It gets the end of each letter and the values that end there.
    fn walk<'a>(
        &'a self,
        mut node: usize,
        text: &str,
        start: usize,
        mut take: impl FnMut(usize, &'a Node) -> bool,
    ) {
        for (at, c) in text[start..].char_indices() {
            if !c.is_alphanumeric() {
                continue;
            }
            for letter in fold::plain(c) {
                let Some(next) = self.child(node, letter) else {
                    return;
                };
                node = next;
            }
            if !take(start + at + c.len_utf8(), &self.nodes[node]) {
                return;
            }
        }
    }

    /// Reads every value whose letters start at `start`.
    fn follow<'a>(
        &'a self,
        root: usize,
        text: &str,
        start: usize,
        is_apart: &dyn Fn() -> bool,
        all: &mut Vec<Match<'a>>,
    ) {
        let mut last_end = start;
        let mut one_number = true;
        self.walk(root, text, start, |end, node| {
            let at = last_letter_start(text, end);
            one_number &= at == last_end || apart::joins_digits(&text[last_end..at]);
            last_end = end;
            for known in &node.known {
                all.extend(self.read(known, text, start..end, one_number, is_apart));
            }
            true
        });
    }

    /// The value at `range`, whose letters are those of `known`, if they are more than a word to
    /// count.
    fn read<'a>(
        &self,
        known: &'a Known,
        text: &str,
        range: Range<usize>,
        one_number: bool,
        is_apart: &dyn Fn() -> bool,
    ) -> Option<Match<'a>> {
        let Range { start, end } = range;
        let mut found = Match {
            range: start..end,
            last: end,
            more: false,
            known,
            certain: true,
            has_title: false,
        };
        let value = &self.values[known.values[0] as usize];
        if !known.form.shape.is_all() {
            let is_core = known.form.shape == Shape::Core;
            if is_core && !known.form.soft && is_apart() {
                if let Some((end, _)) = ending(text, end) {
                    found.range.end = end;
                    found.last = last_letter(text, end);
                    return Some(found);
                }
            }
            let end = end + run(&text[end..], fold::is_silent);
            let rest = apart::rest_of_word(text, end);
            if known.form.soft && !before_vowel(rest) {
                return None;
            }
            found.range.end = end;
            if is_core && !apart::ends_word(text, end) {
                found.more = true;
            }
            let reading = alias::read(known.form, text, start..end);
            found.certain = reading == Reading::Hide;
            return (reading >= Reading::Near).then_some(found);
        }
        // The signs around the whole value are not those around the plain name in it.
        let (before, after) = match known.form.shape {
            Shape::Whole => (value.before.as_str(), value.after.as_str()),
            _ => ("", ""),
        };
        if value.number && !known.long && !one_number {
            return None;
        }
        let (end, more) = self.end(known, after, text, start, end, is_apart)?;
        let letters = start..range.end;
        if alias::is_ordinary(known.form, text, letters) {
            return None;
        }
        let has_before = text[..start].ends_with(before);
        let before = if has_before { before.len() } else { 0 };
        found.range = start - before..end;
        found.more = more;
        Some(found)
    }

    /// Where the value ends if the letters from `start` to `end`, which are all of `known`, are the
    /// value there. The second one tells whether the rest of the word belongs to it.
    fn end(
        &self,
        known: &Known,
        after: &str,
        text: &str,
        start: usize,
        end: usize,
        is_apart: &dyn Fn() -> bool,
    ) -> Option<(usize, bool)> {
        let end = end + run(&text[end..], fold::is_silent);
        let rest = apart::rest_of_word(text, end);
        if known.form.soft && !before_vowel(rest) {
            return None;
        }
        let touch = apart::touch(text, end);
        let ends = touch == Touch::Apart;
        let has_ending = || {
            // `TelAliDan`: a capital starts a word of its own.
            !(ends && rest.starts_with(char::is_uppercase))
                && apart::is_ending(rest)
                // What looks like an ending can be the next name.
                && self.starting(text, end, &|| true).0.is_none()
        };
        let starts_with_capital = text[start..].starts_with(char::is_uppercase);
        let number = self.values[known.values[0] as usize].number;
        let counts = known.long
            || is_apart()
                && !(number && touch == Touch::Number)
                && (ends && !known.form.soft || starts_with_capital && has_ending());
        if !counts {
            return None;
        }
        if rest.is_empty() {
            let has_after = text[end..].starts_with(after);
            return Some((end + if has_after { after.len() } else { 0 }, false));
        }
        Some((end, !has_ending()))
    }
}

impl Value {
    /// Whether it can be the company that a text names with this ending.
    fn fits(&self, legal: Legal) -> bool {
        self.legal.is_some_and(|own| own.fits(legal))
    }

    /// Whether `text` has its words as a table has them. `Can Er` and `Caner` have the same letters.
    fn is_written(&self, text: &str, soft: bool) -> bool {
        let is = |text: &str| {
            let key = alias::identity_key(text, &self.label);
            if !soft {
                return key == self.key;
            }
            let last = self.key.rsplit(' ').next().unwrap_or_default();
            alias::before_vowel(&self.key, last).contains(&key)
        };
        is(text) || fold::unglued(text).is_some_and(|text| is(&text))
    }
}

/// Whether folded `letters` would be found everywhere.
pub fn is_too_short(letters: &str) -> bool {
    letters.chars().count() < if apart::is_number(letters) { 5 } else { 3 }
}

/// The legal ending after the core of a company that ends at `at`, and where it ends.
fn ending(text: &str, at: usize) -> Option<(usize, Legal)> {
    if apart::touch(text, at) != Touch::Apart {
        return None;
    }
    let (length, legal) = alias::legal_ending(&text[at..])?;
    Some((at + length, legal))
}

/// Where the last letter or digit before `end` ends.
fn last_letter(text: &str, end: usize) -> usize {
    text[..end]
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .len()
}

fn last_letter_start(text: &str, end: usize) -> usize {
    let last = text[..end].chars().next_back();
    end - last.map_or(0, char::len_utf8)
}

fn before_vowel(rest: &str) -> bool {
    fold::loose(rest).starts_with(['a', 'e', 'i', 'o', 'u'])
}

/// How many bytes at the start of `text` fit.
fn run(text: &str, fits: impl Fn(char) -> bool) -> usize {
    text.len() - text.trim_start_matches(fits).len()
}

static EMAILS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"[\w.+%'-]*[\w+%-]@[\w-]+(?:\.[\w-]+)+"));
fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// Turkish identity numbers, IBANs, phone numbers and e-mail addresses in `text`. Each place where
/// one can start is tried by itself, so that a wrong guess never hides the number after it. The
/// results can overlap.
pub fn patterns(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut add = |range: Range<usize>, label: &str| {
        spans.push(Span {
            range,
            label: label.to_owned(),
            who: Who::New,
        });
    };
    for found in EMAILS.find_iter(text) {
        add(found.range(), EMAIL);
    }
    let bytes = text.as_bytes();
    let is_digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    for at in (0..bytes.len()).filter(|at| is_digit(*at)) {
        let letters = at.checked_sub(2).and_then(|start| text.get(start..at));
        if let Some(country) = letters.filter(|country| country.is_ascii()) {
            if let Some(length) = iban_length(country, &text[at - 2..]) {
                add(at - 2..at - 2 + length, IBAN);
            }
        }
        if at > 0 && is_digit(at - 1) {
            continue;
        }
        let run = text[at..].bytes().take_while(u8::is_ascii_digit).count();
        if is_tckn(&text[at..at + run]) {
            add(at..at + run, TCKN);
        }
        if let Some(range) = phone(text, at) {
            add(range, PHONE);
        }
    }
    spans
}

struct Digit {
    value: u8,
    end: usize,
    /// Whether something stands between it and the digit before.
    apart: bool,
}

/// The phone number whose first digit is at `at`.
fn phone(text: &str, at: usize) -> Option<Range<usize>> {
    let mut digits: Vec<Digit> = Vec::new();
    let mut gap = 0;
    for (index, c) in text[at..].char_indices() {
        if c.is_ascii_digit() {
            digits.push(Digit {
                value: c as u8,
                end: at + index + 1,
                apart: gap > 0,
            });
            gap = 0;
        } else if " \u{a0}\u{202f}\t().-/".contains(c) && gap < 3 && digits.len() < 20 {
            gap += 1;
        } else {
            break;
        }
    }
    let before = text[..at].strip_suffix(' ').unwrap_or(&text[..at]);
    let has_plus = before.ends_with('+');
    let length = turkish_length(&digits).or_else(|| foreign_length(&digits, has_plus))?;
    let end = digits[length - 1].end;
    let mut start = if has_plus { before.len() - 1 } else { at };
    if text[..start].ends_with('(') && text[start..end].contains(')') {
        start -= 1;
    }
    Some(start..end)
}

/// Ten digits after `0`, `90` or both, or alone in the usual groups.
fn turkish_length(digits: &[Digit]) -> Option<usize> {
    let values: Vec<u8> = digits.iter().map(|digit| digit.value).collect();
    ["00900", "0090", "900", "90", "0", ""]
        .iter()
        .find_map(|prefix| {
            let number = digits.get(prefix.len()..prefix.len() + 10)?;
            let next = digits.get(prefix.len() + 10);
            let area = matches!(number[0].value, b'2'..=b'5' | b'8') && !number[1].apart;
            let fits = values.starts_with(prefix.as_bytes())
                && area
                && !number[2].apart
                && next.is_none_or(|next| next.apart);
            let gaps = |at: &usize| number[*at].apart;
            let is_usual = (1..10).filter(gaps).all(|at| matches!(at, 3 | 6 | 8))
                && ((1..10).any(|at| gaps(&at)) || number[0].value == b'5');
            (fits && (!prefix.is_empty() || is_usual)).then_some(prefix.len() + 10)
        })
}

/// 8 to 15 digits after `+` or `00`, up to the end of a group.
fn foreign_length(digits: &[Digit], has_plus: bool) -> Option<usize> {
    let zeros = digits
        .iter()
        .take_while(|digit| digit.value == b'0')
        .count();
    let prefix = match (has_plus, zeros) {
        (true, 0) => 0,
        (false, 2) => 2,
        _ => return None,
    };
    let is_end = |length: &usize| digits.get(*length).is_none_or(|next| next.apart);
    let most = digits.len().min(prefix + 15);
    (prefix + 8..=most).rev().find(is_end)
}

/// The checksum of a Turkish identity number.
fn is_tckn(digits: &str) -> bool {
    let digits: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    let [d1, d2, d3, d4, d5, d6, d7, d8, d9, tenth, eleventh] = digits[..] else {
        return false;
    };
    if d1 == 0 {
        return false;
    }
    let odd = d1 + d3 + d5 + d7 + d9;
    let even = d2 + d4 + d6 + d8;
    (odd * 7 + 10 * 9 - even) % 10 == tenth && (odd + even + tenth) % 10 == eleventh
}

/// How many signs the IBANs of each country have.
const IBAN_LENGTHS: &str = "AD24 AE23 AL28 AT20 AZ28 BA20 BE16 BG22 BH22 BI27 BR29 BY28 CH21 CR22 \
    CY28 CZ24 DE22 DJ27 DK18 DO28 EE20 EG29 ES24 FI18 FK18 FO18 FR27 GB22 GE22 GI23 GL18 GR27 GT28 \
    HN28 HR21 HU28 IE22 IL23 IQ23 IS26 IT27 JO30 KW30 KZ20 LB28 LC32 LI21 LT20 LU20 LV21 LY25 MC27 \
    MD24 ME22 MK19 MN20 MR27 MT31 MU30 NI28 NL18 NO15 OM23 PK24 PL28 PS29 PT25 QA29 RO24 RS22 RU33 \
    SA24 SC31 SD18 SE24 SI19 SK24 SM27 SO23 ST25 SV28 TL23 TN24 TR26 UA29 VA22 VG24 XK20 YE30";

/// The length of the IBAN at the start of `text`, which begins with `country`. Any signs can stand
/// between its groups, also the end of a line. A Turkish one with a wrong checksum counts too: 24
/// digits after TR are nothing else, and a mistyped one still tells a lot.
fn iban_length(country: &str, text: &str) -> Option<usize> {
    let country = country.to_ascii_uppercase();
    let mut lengths = IBAN_LENGTHS.split_whitespace();
    let length: usize = lengths.find_map(|entry| entry.strip_prefix(&country)?.parse().ok())?;
    let mut signs = String::new();
    let mut gap = 0;
    for (at, c) in text.char_indices() {
        if !c.is_ascii_alphanumeric() {
            gap += 1;
            if gap > 3 || c.is_alphanumeric() {
                return None;
            }
            continue;
        }
        gap = 0;
        signs.push(c.to_ascii_uppercase());
        if signs.len() == length {
            let next = text[at + 1..].bytes().next();
            let ends = !next.is_some_and(|next| next.is_ascii_digit());
            let turkish = country == "TR" && signs[2..].bytes().all(|sign| sign.is_ascii_digit());
            return (ends && (turkish || has_iban_checksum(&signs))).then_some(at + 1);
        }
    }
    None
}

fn has_iban_checksum(signs: &str) -> bool {
    let (start, rest) = signs.split_at(4);
    let value = rest.chars().chain(start.chars()).fold(0, |value, c| {
        let digit = c.to_digit(36).unwrap_or(0);
        (value * if digit < 10 { 10 } else { 100 } + digit) % 97
    });
    value == 1
}

/// Known values and patterns together, in order and without overlap. Where two touch the same
/// text, the longer one takes it all.
pub fn all(finder: &Finder, text: &str, near: &Near) -> Vec<Span> {
    join(finder.find(text, near), patterns(text))
}

/// Grows each span over the letters and digits that touch it, so that its pseudonym stands alone:
/// in `TelTelefon_162` or `Firma_0075` nobody finds it again. Only another pseudonym can touch it.
pub fn stand_alone(text: &str, spans: Vec<Span>) -> Vec<Span> {
    let mut grown: Vec<Span> = Vec::new();
    let mut spans = join(spans, Vec::new()).into_iter().peekable();
    while let Some(mut span) = spans.next() {
        let last_end = grown.last().map_or(0, |last| last.range.end);
        if span.range.end <= last_end {
            merge(&mut grown, span);
            continue;
        }
        let from = last_end.min(span.range.start);
        let before = text[from..span.range.start].trim_end_matches(fold::in_word);
        span.range.start = from + before.len();
        let after = &text[span.range.end..];
        let is_next = spans
            .peek()
            .is_some_and(|next| next.range.start == span.range.end);
        if pseudonym::goes_on(after) && !is_next {
            span.range.end = text.len() - after.trim_start_matches(fold::in_word).len();
        }
        merge(&mut grown, span);
    }
    grown
}

pub fn join(known: Vec<Span>, patterns: Vec<Span>) -> Vec<Span> {
    let mut spans = known;
    spans.extend(patterns);
    spans.sort_by_key(|span| span.range.start);
    let mut joined: Vec<Span> = Vec::new();
    for span in spans {
        merge(&mut joined, span);
    }
    joined
}

/// Adds a span that does not start before the last one. Where they share text, the longer one says
/// what it is, but two known values in one place are neither of them.
fn merge(spans: &mut Vec<Span>, span: Span) {
    let shares = |last: &&mut Span| span.range.start < last.range.end;
    let Some(last) = spans.last_mut().filter(shares) else {
        return spans.push(span);
    };
    let two = span.who != Who::New && last.who != Who::New && span.who != last.who;
    if span.range.len() > last.range.len() {
        last.label = span.label;
        last.who = span.who;
    }
    if two {
        last.who = Who::New;
    }
    last.range.end = last.range.end.max(span.range.end);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(values: &[&str]) -> Finder {
        let mut finder = Finder::default();
        for value in values {
            assert!(finder.add(value, "Firma", 0, false), "{value}");
        }
        finder
    }

    fn found<'a>(finder: &Finder, text: &'a str) -> Vec<&'a str> {
        let spans = all(finder, text, &Near::default());
        spans.into_iter().map(|span| &text[span.range]).collect()
    }

    #[test]
    fn known_values_are_found_in_other_spellings() {
        let mut finder = Finder::default();
        assert!(finder.add("Ayşe Yılmaz", PERSON, 0, false));
        assert!(finder.add("Işık Dağıtım A.Ş.", "Firma", 1, false));
        for name in [
            "Ayşe Yılmaz",
            "AYŞE YILMAZ",
            "AYSE YILMAZ",
            "ayse.yilmaz",
            "Ayşe_Yılmaz",
            "Ayşe\nYılmaz",
            "Ayşe** Yılmaz",
            "Ays\u{327}e  Yılmaz",
            "Işık Dağıtım A.Ş.",
            "ISIK DAGITIM A.S.",
        ] {
            assert_eq!(found(&finder, &format!("({name}) geldi")), [name]);
        }
        assert_eq!(found(&finder, "Ayşen Yılmaz ve Ayşe Yıldız"), [""; 0]);
    }

    #[test]
    fn turkish_endings_stay_outside_the_name() {
        let finder = known(&["Ayşe Yılmaz", "Arçelik", "Kaya"]);
        for (text, name) in [
            ("Ayşe Yılmaz'ın", "Ayşe Yılmaz"),
            ("Ayşe Yılmazın", "Ayşe Yılmaz"),
            ("Ayşe Yılmaz’a", "Ayşe Yılmaz"),
            ("Arçelikten", "Arçelik"),
            ("Arçeliktekiler", "Arçelik"),
            ("Arçeliklerinden", "Arçelik"),
            ("Arçeliğin", "Arçeliğ"),
            ("Kaya'nınki", "Kaya"),
            ("Kayalardan", "Kaya"),
        ] {
            assert_eq!(found(&finder, text), [name], "{text}");
        }
        assert_eq!(found(&finder, "Kayacık Kayseri kayalardan"), [""; 0]);
        // It has six letters or more, so whatever touches it is hidden with it.
        assert_eq!(
            found(&finder, "Arçelikon Telarçelikten"),
            ["Arçelikon", "arçelik"]
        );
    }

    #[test]
    fn short_values_are_not_searched() {
        let mut finder = Finder::default();
        assert!(!finder.add("Su", "Firma", 0, false));
        assert!(!finder.add("1250", "Sayı", 1, false));
        assert!(!finder.add("--", "Değer", 2, false));
        assert!(finder.add("45000", "Sayı", 3, false));
        assert_eq!(found(&finder, "Su 1250 145000 45000 TL"), ["45000"]);
    }

    #[test]
    fn patterns_need_their_checksum() {
        let none = Finder::default();
        for (text, value) in [
            ("no 10000000146.", "10000000146"),
            (
                "TR33 0006 1005 1978 6457 8413 26 nolu",
                "TR33 0006 1005 1978 6457 8413 26",
            ),
            ("TR330006100519786457841327", "TR330006100519786457841327"),
            ("DE89370400440532013000,", "DE89370400440532013000"),
            ("tel: 0 (532) 123 45 67", "0 (532) 123 45 67"),
            ("0532 123 45 67'yi ara", "0532 123 45 67"),
            ("5321234567", "5321234567"),
            ("+90 532 123 45 67", "+90 532 123 45 67"),
            ("+49 30 901820", "+49 30 901820"),
            ("<ayse.yilmaz@ornek.com.tr>", "ayse.yilmaz@ornek.com.tr"),
        ] {
            assert_eq!(found(&none, text), [value], "{text}");
        }
        for text in [
            "10000000147",
            "210000000146",
            "DE89370400440532013001",
            "2025-10-11 12:30:45",
            "1.234.567,89",
            "2122345678",
            "Sipariş 4500012345",
        ] {
            assert_eq!(found(&none, text), [""; 0], "{text}");
        }
    }

    #[test]
    fn no_pattern_hides_the_next_one() {
        const TR: &str = "TR33 0006 1005 1978 6457 8413 26";
        const DE: &str = "DE89 3704 0044 0532 0130 00";
        let none = Finder::default();
        let glued = TR.replace(' ', "");
        for (text, values) in [
            (format!("Fatura2025 {TR}"), vec![TR]),
            (format!("ab20 {TR}"), vec![TR]),
            (format!("DE2025 {glued}"), vec![&*glued]),
            (format!("{TR} {TR}"), vec![TR, TR]),
            (format!("{DE} {TR} {DE}"), vec![DE, TR, DE]),
            (format!("{glued} / {glued}"), vec![&*glued, &*glued]),
            (format!("IBAN{glued}ya"), vec![&*glued]),
            (
                "TR33 0006 1005 1978\r\n6457 8413 26".to_owned(),
                vec!["TR33 0006 1005 1978\r\n6457 8413 26"],
            ),
            ("905321234567".to_owned(), vec!["905321234567"]),
            ("90 532 123 45 67".to_owned(), vec!["90 532 123 45 67"]),
            ("902121234567 no".to_owned(), vec!["902121234567"]),
            ("0532 1234 567".to_owned(), vec!["0532 1234 567"]),
            ("tel05321234567".to_owned(), vec!["05321234567"]),
            ("(532) 123 45 67".to_owned(), vec!["(532) 123 45 67"]),
            (
                "0532 123 45 67 0533 123 45 67".to_owned(),
                vec!["0532 123 45 67", "0533 123 45 67"],
            ),
            ("TC10000000146".to_owned(), vec!["10000000146"]),
            ("10000000146 10000000146".to_owned(), vec!["10000000146"; 2]),
        ] {
            assert_eq!(found(&none, &text), values, "{text}");
        }
        // Where one number ends and the next starts is not always clear, but no digit stays.
        for text in [
            "+90 532 123 45 67 0533 123 45 67",
            // The end of the first and the start of the second look like a phone number too.
            "GB05-7142-1702-5858-0856-25 90406 0363805",
            "+49 30 901820 +90 532 123 45 67",
            "00905321234567 905321234567",
        ] {
            let mut left = text.to_owned();
            for span in all(&none, text, &Near::default()).iter().rev() {
                left.replace_range(span.range.clone(), "");
            }
            assert!(
                !left.contains(|c: char| c.is_ascii_digit()),
                "{text}: {left}"
            );
        }
    }

    #[test]
    fn an_address_with_a_known_name_goes_as_a_whole() {
        let finder = known(&["Ayşe Yılmaz", "Örnek"]);
        let text = "ayse.yilmaz@ornek.com";
        let spans = all(&finder, text, &Near::default());
        assert_eq!(spans.len(), 1);
        assert_eq!(
            (spans[0].range.clone(), spans[0].label.as_str()),
            (0..text.len(), EMAIL)
        );
    }
}
