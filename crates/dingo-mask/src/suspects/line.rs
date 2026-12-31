//! Reads one line and finds what can be a name in it.

use std::ops::Range;

use super::context::{
    self, ACTION_VERBS_AFTER, AFTER_A_PERSON, AFTER_ILE_ENTITY, BEFORE_A_PERSON, DAYS,
    GENERIC_ACTOR_STEMS, LEGAL, MONTHS, NOT_A_NAME_IN_CONTEXT, ROLES, ROLES_BEFORE_LOWER,
    SHORT_FORMS, SIGN_BEFORE, SIGN_VERBS_AFTER, SMALL_IN_HEADINGS, STARTERS, STREET, SURELY_LEGAL,
    TRADES,
};
use super::endings::Letters;
use super::{words, Harmless, Reason};
use crate::pseudonym::Labels;
use crate::{alias, fold};

/// One occurrence found on a line, with the signals needed to group and guess it.
pub struct FoundSpan {
    pub range: Range<usize>,
    pub reason: Reason,
    pub capital: bool,
    pub cased_line: bool,
    pub plain_letters: bool,
    pub ordinary: bool,
    pub context_hit: bool,
    pub company_hit: bool,
    pub person_hit: bool,
    pub initial_form: bool,
    pub sign_short: bool,
}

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
    /// Joined from `ahmet.y` style form.
    initial_form: bool,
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

    fn starts_with_any(&self, list: &str) -> bool {
        context::starts_with_any(list, &self.small, self.letters)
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

    fn is_stopword(&self) -> bool {
        self.is(NOT_A_NAME_IN_CONTEXT)
            || self.is(STARTERS)
            || self.is(ROLES)
            || self.is(BEFORE_A_PERSON)
            || self.is(AFTER_A_PERSON)
            || self.is(STREET)
            || self.is_with_endings(DAYS)
            || self.is_with_endings(MONTHS)
            || self.is(SHORT_FORMS)
    }

    /// Like [`Self::is_stopword`], except month names (`eylül`, `kasım`, `nisan`, ...) remain
    /// eligible when used as a person subject (`eylül onayladı`, `eylül hanım`, `eylül ile görüştük`).
    fn is_stopword_for_actor(&self) -> bool {
        self.is(NOT_A_NAME_IN_CONTEXT)
            || self.is(STARTERS)
            || self.is(ROLES)
            || self.is(BEFORE_A_PERSON)
            || self.is(AFTER_A_PERSON)
            || self.is(STREET)
            || self.is_with_endings(DAYS)
            || self.is(SHORT_FORMS)
    }

    fn is_generic_actor(&self) -> bool {
        self.is_stopword_for_actor()
            || self.is(ROLES_BEFORE_LOWER)
            || self.is(ACTION_VERBS_AFTER)
            || self.starts_with_any(GENERIC_ACTOR_STEMS)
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
            // Merge `ahmet.y` into one token when `last` looks like a name, unknown word, or capital.
            let after_rest = &line[range.end..];
            let continues_dotted = after_rest.starts_with('.')
                && after_rest[1..].starts_with(|c: char| c.is_alphanumeric());
            let merge_initial = gap == "."
                && !continues_dotted
                && text.chars().count() == 1
                && text.chars().all(char::is_alphabetic)
                && tokens.last().is_some_and(|prev| {
                    // Do not merge `Ahmet.O` when `O` is a capitalized sentence-starting pronoun.
                    let sentence_o = prev.capital
                        && text == "O"
                        && prev.text.chars().skip(1).any(char::is_lowercase);
                    !sentence_o
                        && !prev.has_ending
                        && !prev.initial_form
                        && prev.text.chars().count() >= 2
                        && !prev.is(BEFORE_A_PERSON)
                        && !prev.is(LEGAL)
                        && !prev.is(ROLES)
                        && !prev.is(SHORT_FORMS)
                        && (prev.capital
                            || !prev.known
                            || words::is_a_name(prev.text, prev.letters))
                });
            if merge_initial {
                if let Some(prev) = tokens.last_mut() {
                    prev.range.end = range.end;
                    prev.end = range.end;
                    prev.text = &line[prev.range.clone()];
                    prev.small = fold::same_value_key(prev.text);
                    prev.known = false;
                    prev.initial_form = true;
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
                initial_form: false,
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

    pub fn suspects(&self, harmless: &Harmless) -> Vec<FoundSpan> {
        let context_spans = self.ile_entity_spans();
        let mut found = Vec::new();
        let mut at = 0;
        while at < self.tokens.len() {
            if let Some(span_end) = context_spans
                .iter()
                .find(|(s, _)| *s == at)
                .map(|(_, e)| *e)
            {
                let span = self.build_ile_span(at, span_end);
                if self.not_harmless(at, span_end, &span.range, harmless) {
                    found.push(span);
                }
                at = span_end;
                continue;
            }
            let Some((end, mut reason)) = self.run(at) else {
                at += 1;
                continue;
            };
            // Don't swallow the start of an explicit `ile` company span that begins inside `at..end`.
            let clamp = context_spans
                .iter()
                .map(|(s, _)| *s)
                .find(|s| *s > at && *s < end);
            let end = clamp.unwrap_or(end);
            let legal = self.legal_end(at..end);
            let (end, legal_reason) = match legal {
                Some(legal) => {
                    let inside = |token: &&Token| token.range.start < legal;
                    let count = self.tokens[at..].iter().take_while(inside).count();
                    (end.max(at + count), reason.min(Reason::Company))
                }
                None => (end, reason),
            };
            reason = legal_reason;
            let run = &self.tokens[at..end];
            let last = &run[run.len() - 1];
            // The point of `A.Ş.` or trailing initial `Ahmet Y.` belongs to it.
            let point = (last.is("ş şti ltd tic san inc corp")
                || run.len() > 1 && last.is_letter())
                && self.text[last.range.end..].starts_with('.');
            let last_end = last.range.end + usize::from(point);
            let range = run[0].range.start..last_end.max(legal.unwrap_or(0));
            if self.not_harmless(at, end, &range, harmless) {
                let single_ordinary = run.len() == 1
                    && !last.initial_form
                    && words::is_ordinary_for_guess(last.text, last.letters);
                let any_sign = (at..end).any(|i| self.is_signing_initials(i));
                let any_title = (at..end).any(|i| self.has_title(i));
                let any_role_before = self.has_role_before_lower(at);
                let any_action_after = self.action_verb_after_here(end - 1);
                let any_company_trade =
                    run.len() > 1 && run[run.len() - 1].is(TRADES) || legal.is_some();
                let company_hit = reason == Reason::Company || any_company_trade;
                let person_hit =
                    any_title || any_role_before || any_sign || run.iter().any(|t| t.initial_form);
                let context_hit = any_title || any_role_before || any_action_after || any_sign;
                let capital = run.iter().any(|t| t.capital);
                let initial_form =
                    run.iter().any(|t| t.initial_form) || (run.len() > 1 && last.is_letter());
                found.push(FoundSpan {
                    range,
                    reason,
                    capital,
                    cased_line: self.capitals_count,
                    plain_letters: last.letters == Letters::Plain,
                    ordinary: single_ordinary,
                    context_hit,
                    company_hit,
                    person_hit,
                    initial_form,
                    sign_short: any_sign,
                });
            }
            at = end;
        }
        found
    }

    fn not_harmless(
        &self,
        at: usize,
        end: usize,
        range: &Range<usize>,
        harmless: &Harmless,
    ) -> bool {
        let whole = self.tokens[at..end]
            .iter()
            .map(|token| token.text)
            .collect::<Vec<_>>();
        !harmless.has(&whole.join(" ")) && !harmless.has(&self.text[range.clone()])
    }

    /// Finds lowercase `<name> ile <anlaş-/görüş-/...>` spans, even on lines that start with a
    /// capital (e.g. `Dün güven plastik ile anlaşma imzaladık.`). Never merges two people across
    /// `ve`: `ve` stays inside only beside a legal or trade word.
    fn ile_entity_spans(&self) -> Vec<(usize, usize)> {
        if self.is_english {
            return Vec::new();
        }
        let mut spans = Vec::new();
        for (j, token) in self.tokens.iter().enumerate() {
            if j == 0 || token.small != "ile" {
                continue;
            }
            let Some(after) = self.tokens.get(j + 1) else {
                continue;
            };
            if after.gap != " " || !after.starts_with_any(AFTER_ILE_ENTITY) {
                continue;
            }
            // Walk backwards from `ile` to the start of its sentence: a token
            // that starts a sentence after `prev` ends the walk, so words from
            // the previous sentence never join the name. The other guards below
            // (gap, capital, generic actor, `ve`) still bound the phrase.
            let mut start = j;
            while start > 0 {
                let prev = &self.tokens[start - 1];
                let next = &self.tokens[start];
                if next.starts_sentence {
                    break;
                }
                // ". " survives only where `next` does not start a sentence:
                // after a short legal/title token (`A.Ş. ile`, `Dr. Ahmet`).
                let close = matches!(next.gap, " " | "-" | ".") || next.gap == ". ";
                if !close || prev.has_ending {
                    break;
                }
                // On a properly capitalized line, only collect strictly lowercase words.
                if self.capitals_count && prev.capital {
                    break;
                }
                // Allow `ve` only inside a company name beside a legal/trade word (`gıda ve ticaret`),
                // never between two people (`ahmet ve mehmet`).
                let is_ve = prev.small == "ve";
                if is_ve {
                    let beside_company_word = self
                        .tokens
                        .get(start)
                        .is_some_and(|t| t.is(TRADES) || self.is_legal(start))
                        || start >= 2
                            && (self.tokens[start - 2].is(TRADES) || self.is_legal(start - 2));
                    if !beside_company_word {
                        break;
                    }
                }
                let stop = !is_ve
                    && !self.is_legal(start - 1)
                    && !prev.is(TRADES)
                    && prev.is_generic_actor();
                if stop {
                    break;
                }
                start -= 1;
            }
            // Trim leading `ve` / `ile`.
            while start < j && matches!(self.tokens[start].small.as_str(), "ve" | "ile") {
                start += 1;
            }
            // Trim trailing `ve` / `ile`.
            let mut end = j;
            while end > start && matches!(self.tokens[end - 1].small.as_str(), "ve" | "ile") {
                end -= 1;
            }
            if start >= end {
                continue;
            }
            let run = &self.tokens[start..end];
            // Single 1-char token or pure stopword/legal/trade alone isn't a company name.
            if run.len() == 1
                && (run[0].text.chars().count() < 2
                    || run[0].is_generic_actor()
                    || run[0].is(TRADES)
                    || self.is_legal(start))
            {
                continue;
            }
            // Only keep if at least one token isn't purely a generic actor/stopword.
            if run.iter().all(Token::is_generic_actor) {
                continue;
            }
            spans.push((start, end));
        }
        spans
    }

    fn build_ile_span(&self, start: usize, end: usize) -> FoundSpan {
        let run = &self.tokens[start..end];
        let last = &run[run.len() - 1];
        let legal = self.legal_end(start..end);
        let point =
            last.is("ş şti ltd tic san inc corp") && self.text[last.range.end..].starts_with('.');
        let last_end = last.range.end + usize::from(point);
        let range = run[0].range.start..last_end.max(legal.unwrap_or(0));
        let has_company_word = legal.is_some() || last.is(TRADES) || self.is_legal(end - 1);
        let after_company_verb = self.tokens.get(end + 1).is_some_and(|after| {
            after.starts_with_any("anlaşma anlaş sözleşme mutabakat protokol")
        });
        let all_names = run.iter().all(|t| t.is_a_name());
        let company_hit = has_company_word || (after_company_verb && !all_names);
        let person_hit = !company_hit && (all_names || run.iter().any(|t| t.is_a_name()));
        let has_unknown = run.iter().any(|t| !t.known);
        let reason = if company_hit && (has_company_word || run.len() > 1) {
            Reason::Company
        } else if has_unknown {
            Reason::UnknownWord
        } else {
            Reason::PerhapsAName
        };
        let capital = run.iter().any(|t| t.capital);
        FoundSpan {
            range,
            reason,
            capital,
            cased_line: self.capitals_count,
            plain_letters: last.letters == Letters::Plain,
            ordinary: false,
            context_hit: true,
            company_hit,
            person_hit,
            initial_form: false,
            sign_short: false,
        }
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
        let ends_trade = run.len() > 1 && run[run.len() - 1].is(TRADES);
        let is_company = ends_legally || ends_trade;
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

    fn next_is_role_word(&self, at: usize) -> bool {
        self.tokens
            .get(at + 1)
            .is_some_and(|next| next.gap == " " && (next.is(ROLES) || next.small == "ekibi"))
    }

    /// Whether token `at` belongs to the name that the token before it is in.
    fn joins(&self, at: usize) -> bool {
        let (last, token) = (&self.tokens[at - 1], &self.tokens[at]);
        // Join trailing initial in `Ahmet Y.` when followed by `.`.
        if token.is_letter()
            && token.gap == " "
            && self.text[token.range.end..].starts_with('.')
            && !self.text[token.range.end + 1..].starts_with(|c: char| c.is_alphanumeric())
            && !last.has_ending
            && !last.is(ROLES)
            && !last.is(BEFORE_A_PERSON)
            && !last.is(STARTERS)
            && (last.capital || !last.known || last.is_a_name())
        {
            return true;
        }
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
        // Keep trade words attached to a suspected company name (`güven plastik`, `zerkova lojistik`).
        if !token.capital
            && token.is(TRADES)
            && !self.next_is_role_word(at)
            && (last.is_a_name()
                || !last.known
                || last.is(TRADES)
                || self.has_action_verb_after(at))
            && !last.is_stopword()
        {
            return true;
        }
        // Keep lowercase name+surname together before `bey`/`hanım` (`dün ali genç bey`).
        if !last.capital
            && !token.capital
            && !last.is_stopword_for_actor()
            && !token.is_stopword_for_actor()
            && self.has_title(at)
            && (last.is_a_name() || !last.known)
        {
            return true;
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
        if self.capitals_count
            && token.capital
            && !token.is(ROLES)
            && !token.is(BEFORE_A_PERSON)
            && words::is_root(token.text)
            && plain_name(next)
            && self.reason(at + 1).is_some()
            && !token.is(STARTERS)
        {
            return true;
        }
        // In lowercase text, catch `<word> <trade> <action verb>` (e.g. `örnek plastik aradı`).
        !self.capitals_count
            && !token.is_stopword()
            && !token.is(ROLES_BEFORE_LOWER)
            && !token.has_ending
            && next.gap == " "
            && next.is(TRADES)
            && !self.next_is_role_word(at + 1)
            && self.has_action_verb_after(at + 1)
    }

    /// Whether token `at` is a part of `A.Ş.`, `Ltd.` and the like.
    fn is_legal(&self, at: usize) -> bool {
        let next = self.tokens.get(at + 1);
        self.tokens[at].is(LEGAL)
            || self.tokens[at].is("a") && next.is_some_and(|next| next.is("ş") && next.gap == ".")
    }

    /// Two or three capital initials that sign or approve something (`AY onayladı`, `onay: AY`).
    fn is_signing_initials(&self, at: usize) -> bool {
        let token = &self.tokens[at];
        let len = token.text.chars().count();
        if !(2..=3).contains(&len)
            || !self.capitals_count
            || !token.text.chars().all(char::is_uppercase)
            || token.is(SHORT_FORMS)
            || token.is(LEGAL)
            || token.is_place()
        {
            return false;
        }
        let after = self.tokens.get(at + 1);
        let before = at.checked_sub(1).map(|i| &self.tokens[i]);
        after.is_some_and(|next| next.gap == " " && next.is_with_endings(SIGN_VERBS_AFTER))
            || before.is_some_and(|prev| {
                prev.is(SIGN_BEFORE) && matches!(token.gap, " " | ":" | ": " | " - ")
            })
    }

    /// Directly after a role word (`müdürü`, `avukat`, `sahibi`, `ekibinden`).
    fn has_role_before_lower(&self, at: usize) -> bool {
        if self.is_english || at == 0 {
            return false;
        }
        let token = &self.tokens[at];
        let prev = &self.tokens[at - 1];
        if self.capitals_count && (token.capital || prev.capital) {
            return false;
        }
        let looks_name =
            !self.capitals_count || token.is_a_name() || !token.known || self.has_title(at);
        looks_name
            && prev.is(ROLES_BEFORE_LOWER)
            && matches!(token.gap, " " | ":" | ": ")
            && token.text.chars().count() >= 2
            && !token.is_stopword()
            && !token.is(TRADES)
            && !token.is(LEGAL)
            && !token.is(ROLES_BEFORE_LOWER)
            && !token.is(ACTION_VERBS_AFTER)
    }

    /// Whether token `at` stands directly before a strong actor verb (`aradı`, `ödedi`, `onayladı`).
    /// Used on all lines to prevent guessing `harmless` on a subject of an action verb.
    fn action_verb_after_here(&self, at: usize) -> bool {
        if self.is_english {
            return false;
        }
        let token = &self.tokens[at];
        let Some(next) = self.tokens.get(at + 1) else {
            return false;
        };
        next.gap == " "
            && next.is(ACTION_VERBS_AFTER)
            && token.text.chars().count() >= 2
            && !token.is_stopword_for_actor()
            && !token.is(TRADES)
            && !token.is(LEGAL)
            && !token.is(ROLES_BEFORE_LOWER)
            && !token.is(ACTION_VERBS_AFTER)
    }

    /// Lowercase subject before a strong actor verb (`dün x aradı`, `x ödedi`, `ayda onayladı`).
    fn has_action_verb_after(&self, at: usize) -> bool {
        if !self.action_verb_after_here(at) {
            return false;
        }
        let token = &self.tokens[at];
        !self.capitals_count || (!token.capital && token.is_a_name())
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
        if token.initial_form {
            return Some(if token.capital {
                Reason::UnknownCapital
            } else {
                Reason::UnknownWord
            });
        }
        if self.is_signing_initials(at) {
            return Some(Reason::ShortForm);
        }
        let also_a_name = token.is_a_name();
        if self.has_title(at) && !token.is_stopword_for_actor() {
            return Some(Reason::Title);
        }
        if self.has_role_before_lower(at) {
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
        if self.has_action_verb_after(at) {
            return Some(if also_a_name {
                Reason::AlsoAName
            } else {
                Reason::PerhapsAName
            });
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
