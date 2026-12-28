//! Reads one line and finds what can be a name in it.

use std::ops::Range;

use super::context::{
    self, AFTER_A_PERSON, BEFORE_A_PERSON, DAYS, LEGAL, MONTHS, ROLES, SHORT_FORMS,
    SMALL_IN_HEADINGS, STARTERS, STREET, SURELY_LEGAL, TRADES,
};
use super::endings::Letters;
use super::{words, Harmless, Reason};
use crate::pseudonym::Labels;
use crate::{alias, fold};

/// One word of a line.
struct Token<'a> {
    text: &'a str,
    range: Range<usize>,
    /// Where the ending after an apostrophe stops, or the word.
    end: usize,
    /// In small letters.
    small: String,
    capital: bool,
    starts_sentence: bool,
    /// An ending follows after an apostrophe; the text stops before it.
    has_ending: bool,
    known: bool,
    letters: Letters,
    /// What stands between this word and the last one.
    gap: &'a str,
}

impl Token<'_> {
    fn is(&self, list: &str) -> bool {
        context::has(list, &self.small, self.letters)
    }

    /// The same with endings.
    fn is_with_endings(&self, list: &str) -> bool {
        context::has_with_endings(list, &self.small, self.letters)
    }

    fn is_letter(&self) -> bool {
        self.capital && self.text.chars().count() == 1
    }

    fn is_a_name(&self) -> bool {
        words::is_a_name(self.text, self.letters) && !self.is(STARTERS)
    }

    /// `Denize`: the ending is the last thing of a name.
    fn is_a_name_with_an_ending(&self) -> bool {
        self.known
            && !self.is_a_name()
            && !words::is_root(self.text)
            && words::starts_with_a_name(self.text, self.letters)
    }

    fn is_place(&self) -> bool {
        words::is_place(self.text, self.letters)
    }
}

pub struct Line<'a> {
    text: &'a str,
    tokens: Vec<Token<'a>>,
    /// The capitals say something. In a heading or in capitals only, they do not.
    capitals_count: bool,
    /// Nothing has a capital, so that one is not missed.
    no_capitals: bool,
    is_english: bool,
}

impl<'a> Line<'a> {
    pub fn read(line: &'a str, labels: &Labels, letters: Letters) -> Self {
        let pseudonyms = labels.find(line);
        let mut tokens: Vec<Token<'a>> = Vec::new();
        for range in words_of(line) {
            let next = pseudonyms.partition_point(|one| one.range.end <= range.start);
            let is_hidden = pseudonyms
                .get(next)
                .is_some_and(|one| one.range.start < range.end);
            if is_hidden || is_in_number_plate(line, &range) {
                continue;
            }
            let last = tokens.last();
            let gap = &line[last.map_or(0, |last| last.end)..range.start];
            let text = &line[range.clone()];
            // `O'Brien` goes on with a word, `Barış'la` with an ending.
            let is_word = text.starts_with(char::is_uppercase) && text.contains(char::is_lowercase);
            if !is_word && is_after_apostrophe(&line[..range.start]) {
                match tokens.last_mut() {
                    Some(last) if is_apostrophe(gap) => {
                        last.has_ending = true;
                        last.end = range.end;
                    }
                    _ => {}
                }
                continue;
            }
            tokens.push(Token {
                text,
                small: fold::same_value_key(text),
                capital: text.starts_with(char::is_uppercase),
                starts_sentence: starts_sentence(last, gap) && !is_quoted(line, &range),
                has_ending: false,
                known: words::is_known(text, letters),
                letters,
                gap,
                end: range.end,
                range,
            });
        }
        let no_capitals = !tokens.iter().any(|token| token.capital);
        let small = |token: &Token| token.text.contains(char::is_lowercase);
        let in_heading = |token: &Token| token.capital || token.is(SMALL_IN_HEADINGS);
        let heading = tokens.len() > 2 && tokens.iter().all(in_heading);
        Self {
            text: line,
            is_english: letters == Letters::English,
            capitals_count: tokens.iter().any(small) && !no_capitals && !heading,
            no_capitals,
            tokens,
        }
    }

    pub fn suspects(&self, harmless: &Harmless) -> Vec<(Range<usize>, Reason)> {
        let mut found = Vec::new();
        let mut at = 0;
        while at < self.tokens.len() {
            let Some((end, reason)) = self.run(at) else {
                at += 1;
                continue;
            };
            let legal = self.legal_end(at..end);
            let (end, reason) = match legal {
                Some(legal) => {
                    let inside = |token: &&Token| token.range.start < legal;
                    let count = self.tokens[at..].iter().take_while(inside).count();
                    (end.max(at + count), reason.min(Reason::Company))
                }
                None => (end, reason),
            };
            let run = &self.tokens[at..end];
            let last = &run[run.len() - 1];
            // The point of `A.Ş.` belongs to it.
            let point = last.is("ş şti ltd tic san inc corp")
                && self.text[last.range.end..].starts_with('.');
            let last = last.range.end + usize::from(point);
            let range = run[0].range.start..last.max(legal.unwrap_or(0));
            let whole = run.iter().map(|token| token.text).collect::<Vec<_>>();
            if !harmless.has(&whole.join(" ")) && !harmless.has(&self.text[range.clone()]) {
                found.push((range, reason));
            }
            at = end;
        }
        found
    }

    /// Where the legal ending of the company in `run` ends: `San. ve Tic. A.Ş.` goes on after its
    /// `San.`
    fn legal_end(&self, run: Range<usize>) -> Option<usize> {
        let name = run.clone().take_while(|at| !self.is_legal(*at)).last()?;
        let end = self.tokens[name].range.end;
        if self.tokens[name].has_ending {
            return None;
        }
        let (length, _) = alias::legal_ending(&self.text[end..])?;
        Some(end + length)
    }

    /// The name that starts at token `at`: where it ends, and the reason for it.
    fn run(&self, at: usize) -> Option<(usize, Reason)> {
        let context = || {
            let company = self.is_before_legal(at).then_some(Reason::Company);
            company.or_else(|| self.can_start(at).then_some(Reason::Capital))
        };
        let mut reason = self.reason(at).or_else(context)?;
        let mut end = at + 1;
        while end < self.tokens.len() && self.joins(end) {
            reason = reason.min(self.reason(end).unwrap_or(Reason::Capital));
            end += 1;
        }
        let run = &self.tokens[at..end];
        if run.iter().all(Token::is_letter) {
            return None;
        }
        let ends_legally = self.is_legal(end - 1) && !(at..end).all(|at| self.is_legal(at));
        let is_company =
            ends_legally || self.capitals_count && run.len() > 1 && run[run.len() - 1].is(TRADES);
        let is_street = self
            .tokens
            .get(end)
            .is_some_and(|next| next.is(STREET) && next.gap == " ");
        if is_street {
            return None;
        }
        let short_form = |token: &Token| {
            !token.known
                && token.text.chars().count() < 5
                && !token.text.contains(char::is_lowercase)
        };
        let telling = |token: &Token| !token.known && !short_form(token) || token.is_a_name();
        let in_a_row = run.iter().filter(|token| token.capital).count() > 1;
        if is_company {
            reason = reason.min(Reason::Company);
        } else if self.capitals_count && in_a_row && run.iter().any(telling) {
            reason = reason.min(Reason::CapitalsInARow);
        }
        Some((end, reason))
    }

    /// Whether token `at` belongs to the name that the token before it is in.
    fn joins(&self, at: usize) -> bool {
        let (last, token) = (&self.tokens[at - 1], &self.tokens[at]);
        let close = match token.gap {
            "" | " " | "-" | "'" | "\u{2019}" => true,
            "." | ". " => last.is_letter() || self.is_legal(at - 1),
            _ => false,
        };
        if !close
            || last.has_ending
            || last.is_a_name_with_an_ending()
            || token.is(ROLES)
            || token.is(BEFORE_A_PERSON)
            || token.is(STREET)
        {
            return false;
        }
        if self.is_legal(at) {
            return token.capital || !self.capitals_count;
        }
        if token.is_with_endings(AFTER_A_PERSON) {
            return false;
        }
        if self.capitals_count {
            last.capital && token.capital
                || !last.capital && !token.capital && last.is_a_name() && token.is_a_name()
        } else {
            self.reason(at).is_some() || self.is_before_legal(at)
        }
    }

    /// Whether token `at` is one of the last three words before `A.Ş.` or `Ltd.` in a line whose
    /// capitals say nothing, as in `AKDENİZ BİLİŞİM A.Ş.`
    fn is_before_legal(&self, at: usize) -> bool {
        let is_part = |token: &Token| {
            token.text.chars().count() > 1
                && !token.has_ending
                && !token.is(ROLES)
                && !token.is(STARTERS)
                && (!token.known || words::is_root(token.text))
        };
        let mut pairs = self.tokens[at..].windows(2).take(3).enumerate();
        !self.capitals_count
            && pairs
                .by_ref()
                .take_while(|(_, pair)| is_part(&pair[0]) && pair[1].gap == " ")
                .any(|(count, pair)| {
                    let next = at + count + 1;
                    pair[1].is(SURELY_LEGAL) || pair[1].is("a") && self.is_legal(next)
                })
    }

    /// Whether a name can start with token `at` although nothing about it says so: with the letter
    /// of `A. Yılmaz`, or with the first word of a sentence in `Örnek Gıda`.
    fn can_start(&self, at: usize) -> bool {
        let token = &self.tokens[at];
        let Some(next) = self.tokens.get(at + 1) else {
            return false;
        };
        if token.is_letter() {
            return token.gap != "." && next.capital && !self.is_legal(at + 1);
        }
        let plain_name = |token: &Token| token.known && !token.is_a_name();
        self.capitals_count
            && token.capital
            && !token.is(ROLES)
            && !token.is(BEFORE_A_PERSON)
            && words::is_root(token.text)
            && plain_name(next)
            && self.reason(at + 1).is_some()
            && !token.is(STARTERS)
    }

    /// Whether token `at` is a part of `A.Ş.`, `Ltd.` and the like.
    fn is_legal(&self, at: usize) -> bool {
        let next = self.tokens.get(at + 1);
        self.tokens[at].is(LEGAL)
            || self.tokens[at].is("a") && next.is_some_and(|next| next.is("ş") && next.gap == ".")
    }

    /// Why token `at` alone can be a name.
    fn reason(&self, at: usize) -> Option<Reason> {
        let token = &self.tokens[at];
        let length = token.text.chars().count();
        if length < 2
            || self.is_legal(at)
            || token.is(BEFORE_A_PERSON)
            || token.is_with_endings(AFTER_A_PERSON)
            || token.is(STREET)
        {
            return None;
        }
        let also_a_name = token.is_a_name();
        if self.has_title(at) && (!token.known || also_a_name || self.is_capital(token)) {
            return Some(Reason::Title);
        }
        let in_capitals = !token.text.contains(char::is_lowercase) && self.capitals_count;
        if !token.known {
            let reason = if in_capitals && length < 5 {
                Reason::ShortForm
            } else if self.is_capital(token) {
                Reason::UnknownCapital
            } else {
                Reason::UnknownWord
            };
            return (length > 2 || self.is_capital(token)).then_some(reason);
        }
        if self.is_date(at) || token.is(ROLES) {
            return None;
        }
        let beside = |other: Option<&Token>, gap: &str| {
            gap == " " && other.is_some_and(|other| other.capital && !other.is_place())
        };
        let next = self.tokens.get(at + 1);
        let before_capital = self.is_capital(token)
            && !token.has_ending
            && beside(next, next.map_or("", |next| next.gap));
        if !also_a_name && token.is_place() {
            // `Bursa` says nothing, `Bursa Devlet Hastanesi` does.
            return before_capital.then_some(Reason::Capital);
        }
        if token.capital && token.has_ending && !token.is(SHORT_FORMS) {
            return Some(Reason::EndingAfterApostrophe);
        }
        let says_nothing = token.starts_sentence || !self.capitals_count;
        if also_a_name && token.capital
            || (self.no_capitals || token.capital && says_nothing)
                && words::starts_with_a_name(token.text, token.letters)
            || !token.capital && words::is_common_first_name(token.text, token.letters)
        {
            return Some(
                if self.is_capital(token) && !token.starts_sentence && !token.is_place() {
                    Reason::AlsoAName
                } else {
                    Reason::PerhapsAName
                },
            );
        }
        let after_capital = beside(at.checked_sub(1).map(|at| &self.tokens[at]), token.gap);
        let in_a_row = before_capital || after_capital;
        if !self.is_capital(token)
            || token.starts_sentence
            || token.is(SHORT_FORMS)
            || token.is(STARTERS) && !in_a_row
        {
            return None;
        }
        Some(if in_capitals && length < 5 {
            Reason::ShortForm
        } else if in_a_row || self.is_english || words::is_root(token.text) {
            Reason::Capital
        } else if words::starts_with_a_name(token.text, token.letters) {
            Reason::AlsoAName
        } else {
            // A name takes its endings after an apostrophe, but not everybody writes it.
            Reason::PerhapsAName
        })
    }

    fn is_capital(&self, token: &Token) -> bool {
        token.capital && self.capitals_count
    }

    fn has_title(&self, at: usize) -> bool {
        let token = &self.tokens[at];
        let before = at.checked_sub(1).map(|at| &self.tokens[at]);
        let after = self.tokens.get(at + 1);
        !token.is(ROLES)
            && (before.is_some_and(|before| {
                before.is(BEFORE_A_PERSON) && matches!(token.gap, " " | ". " | ".")
            }) || after.is_some_and(|after| {
                // `Dün Usta Yılmaz aradı`: the title belongs to the name after it.
                after.gap == " " && after.is_with_endings(AFTER_A_PERSON) && !token.is(STARTERS)
            }))
    }

    /// Whether token `at` is a day, or a month beside a number.
    fn is_date(&self, at: usize) -> bool {
        let token = &self.tokens[at];
        let has_digit = |gap: &str| gap.contains(|c: char| c.is_ascii_digit());
        let next = self.tokens.get(at + 1);
        token.is_with_endings(DAYS)
            || token.is_with_endings(MONTHS)
                && (has_digit(token.gap)
                    || next.is_some_and(|next| has_digit(next.gap) || next.is(MONTHS)))
    }
}

/// Whether the word is the letters of `34 ABC 123`.
fn is_in_number_plate(line: &str, range: &Range<usize>) -> bool {
    let is_digit = |c: char| c.is_ascii_digit();
    line[range.clone()].chars().count() < 4
        && line[range.clone()].chars().all(char::is_uppercase)
        && line[..range.start].trim_end().ends_with(is_digit)
        && line[range.end..].trim_start().starts_with(is_digit)
}

fn is_apostrophe(gap: &str) -> bool {
    matches!(gap, "'" | "\u{2019}" | "`" | "\u{b4}")
}

/// Whether what follows `before` is the ending of its last word, as in `Barış'la`.
fn is_after_apostrophe(before: &str) -> bool {
    let mut signs = before.chars().rev();
    signs
        .next()
        .is_some_and(|c| is_apostrophe(c.encode_utf8(&mut [0; 4])))
        && signs.next().is_some_and(char::is_alphanumeric)
}

/// Whether a word after `gap` has its capital only because a sentence or a cell starts there. In
/// doubt it does not, because then the word is asked about.
fn starts_sentence(last: Option<&Token>, gap: &str) -> bool {
    let Some(last) = last else {
        // With letters, a pseudonym or an address stands before the word.
        return !gap.contains(char::is_alphabetic);
    };
    let is_short = last.is_letter() || last.is(BEFORE_A_PERSON) || last.is(LEGAL);
    if is_short && matches!(gap, "." | ". ") {
        return false;
    }
    let mut ended = false;
    gap.chars().any(|c| {
        let starts = ended && c.is_whitespace() || "|;\t\u{2022}".contains(c);
        // Quotes and brackets can stand between the point and the space.
        ended = ".!?…".contains(c) || ended && !c.is_alphanumeric();
        starts
    })
}

/// Whether quotes stand on both sides of the word: `"Kutu" siparişi iptal etti`.
fn is_quoted(line: &str, range: &Range<usize>) -> bool {
    line[..range.start].ends_with(['"', '\'', '“', '„', '‘', '«', '»'])
        && line[range.end..].starts_with(['"', '\'', '”', '“', '’', '»', '«'])
}

/// Longer runs of letters are data.
const LONGEST: usize = 40;

/// The words of `line` that can be a part of a name: no addresses, and no codes such as
/// `F7B6HT2ETFG`. A capital inside a word starts a new one, as in `AyşeYılmaz`.
fn words_of(line: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = 0;
    for part in line.split_inclusive(|c: char| c.is_whitespace() || ",;|\"()<>".contains(c)) {
        let is_address = part.contains('@') || part.contains("://") || part.starts_with("www.");
        let words = if is_address {
            Vec::new()
        } else {
            fold::words(part)
        };
        let has_digits = part.contains(|c: char| c.is_ascii_digit());
        for word in words {
            let text = &part[word.range.clone()];
            let runs = runs_of(text, |last, next| last.is_numeric() != next.is_numeric());
            for run in &runs {
                let text = &text[run.clone()];
                let length = text.chars().count();
                let is_code = match runs.len() {
                    1 => has_digits && length < 5 && !text.contains(char::is_lowercase),
                    2 => length < 4 || length == 4 && !text.contains(char::is_lowercase),
                    _ => true,
                };
                if text.starts_with(char::is_numeric) || is_code || length > LONGEST {
                    continue;
                }
                let at = start + word.range.start + run.start;
                let new_word = |last: char, next: char| last.is_lowercase() && next.is_uppercase();
                let parts = runs_of(text, new_word).into_iter();
                found.extend(parts.map(|part| at + part.start..at + part.end));
            }
        }
        start += part.len();
    }
    found
}

/// The parts of `text` between the places where `changes` is true for the letters on both sides.
fn runs_of(text: &str, changes: impl Fn(char, char) -> bool) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut start = 0;
    let mut last = None;
    for (at, c) in text.char_indices() {
        if last.is_some_and(|last| changes(last, c)) {
            runs.push(start..at);
            start = at;
        }
        last = Some(c);
    }
    if start < text.len() {
        runs.push(start..text.len());
    }
    runs
}
