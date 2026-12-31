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

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;

pub use judge::{sort_with, Judge, JudgeError, Judged};
use serde::Serialize;

use crate::pseudonym::Labels;
use crate::{alias, fold};
use endings::Letters;
use line::{FoundSpan, Line};

/// What the engine takes a suspect for. Everything on the list starts hidden until the user
/// opens it, so this is only `person` or `company`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Guess {
    Person,
    Company,
}

/// Something that can be a name, with all its places and short spellings in one entry.
#[derive(Clone, PartialEq, Serialize)]
pub struct Suspect {
    /// As the text writes it in its first place, without endings where they are plain to see.
    pub name: String,
    pub places: usize,
    /// Whether a place has it without a capital, so that `umut` can be a name there.
    pub small: bool,
    pub example: Example,
    /// The strongest of the reasons in all its places.
    pub reason: Reason,
    /// What the engine takes it for (`person` or `company`).
    pub guess: Guess,
    /// Ordinary word in small letters that is unlikely as a name (hint for grouping in the UI).
    pub unlikely: bool,
    /// Other spellings in the text that belong to this entry.
    pub also: Vec<String>,
    /// Another entry that this one looks like a typing mistake of.
    pub like: Option<String>,
    /// What a [`Judge`] said, if one was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judged: Option<Judged>,
}

/// A few words around the first place with the strongest reason.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Example {
    pub before: String,
    pub name: String,
    pub after: String,
}

/// Why something is on the list. The most likely names come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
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
            .field("guess", &self.guess)
            .field("unlikely", &self.unlikely)
            .field("judged", &self.judged)
            .finish_non_exhaustive()
    }
}

/// What the user has called harmless. It is never asked about again, in capitals or small letters,
/// or with an ending after an apostrophe. Without the apostrophe it is another entry: when `Can` is
/// harmless, `Candan` can still be a person, and so can `Can Kaya` when both words are.
#[derive(Default)]
pub struct Harmless(HashSet<String>);

impl<'a> FromIterator<&'a str> for Harmless {
    fn from_iter<I: IntoIterator<Item = &'a str>>(names: I) -> Self {
        Self(names.into_iter().map(fold::same_value_key).collect())
    }
}

impl Harmless {
    fn has(&self, name: &str) -> bool {
        !self.0.is_empty() && self.0.contains(&fold::same_value_key(name))
    }
}

/// Everything in the masked `texts` that can be a name, the most likely first. `own_labels` are the
/// labels of pseudonyms that the rules of the user add.
pub fn list<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    own_labels: &[&str],
    harmless: &Harmless,
) -> Vec<Suspect> {
    let mut listing = Listing::new(own_labels.iter().copied(), harmless);
    texts.into_iter().for_each(|text| listing.read(text));
    listing.finish()
}

/// Internal entry collected while reading texts.
struct Entry {
    order: usize,
    suspect: Suspect,
    all_small_in_cased: bool,
    all_plain: bool,
    all_ordinary: bool,
    any_context: bool,
    any_company: bool,
    any_person: bool,
    any_sign_short: bool,
    any_initial_form: bool,
}

/// The list while the texts are read.
pub(crate) struct Listing<'a> {
    labels: Labels,
    harmless: &'a Harmless,
    found: Found,
    known_words: HashSet<String>,
    known_names: Vec<String>,
}

impl<'a> Listing<'a> {
    pub fn new<'b>(own_labels: impl Iterator<Item = &'b str>, harmless: &'a Harmless) -> Self {
        Self {
            labels: Labels::new(own_labels),
            harmless,
            found: Found::default(),
            known_words: HashSet::new(),
            known_names: Vec::new(),
        }
    }

    /// Adds names already known to the vault so their words are never marked `unlikely` and so
    /// ambiguous short forms are not folded into a single new suspect.
    pub fn add_known_words<'b>(&mut self, names: impl IntoIterator<Item = &'b str>) {
        for name in names {
            self.known_names.push(name.to_owned());
            for word in fold::words(name) {
                self.known_words.insert(word.folded);
            }
        }
    }

    pub fn read(&mut self, text: &str) {
        if text.contains(char::is_alphabetic) {
            self.read_as(text, letters_of(text));
        }
    }

    /// Reads the name of a file, which many people write without Turkish letters: `musteriler`.
    pub fn read_file_name(&mut self, name: &str) {
        let letters = match letters_of(name) {
            Letters::Turkish if !name.contains(is_turkish) => Letters::Plain,
            letters => letters,
        };
        self.read_as(name, letters);
    }

    fn read_as(&mut self, text: &str, letters: Letters) {
        for line in text.lines() {
            for span in Line::read(line, &self.labels, letters).suspects(self.harmless) {
                self.found.add(line, span);
            }
        }
    }

    pub fn finish(self) -> Vec<Suspect> {
        let mut entries: Vec<Entry> = self.found.0.into_values().collect();
        entries.sort_by_key(|e| (e.order,));

        // 1. Fold short forms and longer-name sub-forms into `also` when unambiguous.
        let alive = merge_short_forms(&mut entries, &self.known_names);

        // 2. Collect every word belonging to a known or suspected multi-word name.
        let mut protected_words = self.known_words;
        for &idx in &alive {
            let e = &entries[idx];
            if is_multi_word(&e.suspect.name) || !e.suspect.also.is_empty() {
                for word in fold::words(&e.suspect.name) {
                    protected_words.insert(word.folded);
                }
                for alt in &e.suspect.also {
                    for word in fold::words(alt) {
                        protected_words.insert(word.folded);
                    }
                }
            }
        }

        // 3. Assign `guess` (person/company only) and `unlikely` to each surviving entry.
        for &idx in &alive {
            entries[idx].suspect.unlikely = is_unlikely(&entries[idx], &protected_words);
            entries[idx].suspect.guess = guess_of(&entries[idx]);
        }

        // 4. Compute `like` typo hints across surviving entries (never merges).
        assign_like_hints(&mut entries, &alive);

        // 5. Sort in priority order, with `unlikely` entries last.
        let keep: HashSet<usize> = alive.into_iter().collect();
        let mut all: Vec<Entry> = entries
            .into_iter()
            .enumerate()
            .filter_map(|(i, e)| keep.contains(&i).then_some(e))
            .collect();
        all.sort_by_key(|e| {
            (
                e.suspect.unlikely,
                e.suspect.reason,
                Reverse(e.suspect.places),
                e.order,
            )
        });
        all.into_iter().map(|e| e.suspect).collect()
    }
}

/// Whether `word` is ordinary Turkish, whatever its capitals. Many names are too.
pub(crate) fn is_word(word: &str) -> bool {
    words::is_known(word, Letters::Turkish)
}

/// Whether people have `word` as their name.
pub(crate) fn is_name(word: &str) -> bool {
    words::is_a_name(word, Letters::Turkish)
}

/// The same for a word that can be written without Turkish letters: `AYSE`.
pub(crate) fn is_name_in_any_letters(word: &str) -> bool {
    is_name(word) || word.is_ascii() && words::is_a_name(word, Letters::Plain)
}

fn is_turkish(c: char) -> bool {
    "çğışöüÇĞİŞÖÜ".contains(c)
}

/// How a text is to be read. One of some length without any letter that only Turkish has was typed
/// without them: `musteri` is meant to be `müşteri`.
fn letters_of(text: &str) -> Letters {
    let words = || text.split_whitespace();
    let is_english =
        |word: &&str| context::has(context::ENGLISH, &word.to_lowercase(), Letters::English);
    if words().filter(is_english).count() * 10 > words().count() {
        Letters::English
    } else if words().nth(3).is_none() || text.contains(is_turkish) {
        Letters::Turkish
    } else {
        Letters::Plain
    }
}

fn exact_key(text: &str) -> String {
    fold::same_value_key(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn compact_key(text: &str) -> String {
    fold::loose(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Structural kind of a short form so that a single-word name (`Caner`, `Ercan`, `Asu`, `Selina`)
/// never matches a concatenated multi-word or initial form (`Can Er`, `Ali Su`, `Selin Ay`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FormKind {
    Word,
    MultiWord,
    Initial,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FormKey {
    kind: FormKind,
    exact: String,
    loose: String,
}

impl FormKey {
    fn new(kind: FormKind, raw: impl AsRef<str>) -> Option<Self> {
        let s = raw.as_ref();
        let exact = exact_key(s);
        let loose = compact_key(s);
        (loose.chars().count() >= 2).then_some(Self { kind, exact, loose })
    }

    fn from_words(kind: FormKind, words: &[&str]) -> Option<Self> {
        let exact: String = words.iter().map(|w| exact_key(w)).collect();
        let loose: String = words.iter().map(|w| compact_key(w)).collect();
        (loose.chars().count() >= 2).then_some(Self { kind, exact, loose })
    }
}

fn child_form_kind(name: &str, initial_form: bool) -> FormKind {
    let words = fold::words(name);
    let has_single_letter_word = words.len() > 1
        && words
            .iter()
            .any(|w| name[w.range.clone()].chars().count() == 1);
    if initial_form || name.contains('.') || has_single_letter_word {
        FormKind::Initial
    } else if words.len() >= 2 || fold::unglued(name).is_some() {
        FormKind::MultiWord
    } else {
        FormKind::Word
    }
}

fn is_multi_word(name: &str) -> bool {
    fold::words(name).len() > 1
}

fn name_has_strong_legal(name: &str) -> bool {
    if alias::company(name).is_some() {
        return true;
    }
    let words = fold::words(name);
    if words.len() > 1 {
        let last = fold::same_value_key(&name[words[words.len() - 1].range.clone()]);
        return context::has(context::LEGAL, &last, Letters::Turkish);
    }
    false
}

/// A full person name whose last word happens to be a trade word (`Ahmet Çelik`):
/// a common first name in front of a known surname. A legal ending still wins,
/// so `Ahmet Çelik A.Ş.` stays a company.
fn looks_like_person_full_name(name: &str) -> bool {
    if name_has_strong_legal(name) {
        return false;
    }
    let words = fold::words(name);
    if words.len() < 2 {
        return false;
    }
    let first = &name[words[0].range.clone()];
    let last = &name[words[words.len() - 1].range.clone()];
    let is_first = words::is_common_first_name(first, Letters::Turkish)
        || (first.is_ascii() && words::is_common_first_name(first, Letters::Plain));
    let is_last = words::is_a_name(last, Letters::Turkish)
        || (last.is_ascii() && words::is_a_name(last, Letters::Plain));
    is_first && is_last
}

fn name_has_legal_or_trade(name: &str) -> bool {
    if name_has_strong_legal(name) {
        return true;
    }
    if looks_like_person_full_name(name) {
        return false;
    }
    let words = fold::words(name);
    if words.len() > 1 {
        let last = fold::same_value_key(&name[words[words.len() - 1].range.clone()]);
        return context::has(context::TRADES, &last, Letters::Turkish);
    }
    false
}

fn has_legal_or_trade(entry: &Entry) -> bool {
    if name_has_strong_legal(&entry.suspect.name) {
        return true;
    }
    if looks_like_person_full_name(&entry.suspect.name) {
        return false;
    }
    entry.any_company
        || entry.suspect.reason == Reason::Company
        || name_has_legal_or_trade(&entry.suspect.name)
}

/// Typed short forms that belong to a multi-word entry.
fn parent_forms_for(name: &str, is_company: bool) -> HashSet<FormKey> {
    let mut keys = HashSet::new();
    let words = fold::words(name);
    if words.len() < 2 {
        return keys;
    }
    let self_exact = exact_key(name);
    let insert = |keys: &mut HashSet<FormKey>, form: Option<FormKey>| {
        if let Some(form) = form {
            // Keep `MultiWord` self-key so glued CamelCase (`AyşeYılmaz`, 1 token) can still match
            // its spaced parent (`Ayşe Yılmaz`, 2 tokens). Pass 1 enforces `word_counts[p] > word_counts[i]`.
            if form.kind == FormKind::MultiWord || form.exact != self_exact {
                keys.insert(form);
            }
        }
    };

    if is_company {
        let core = alias::company(name).map(|(core, _)| core).unwrap_or(name);
        let core_words = fold::words(core);
        let mut word_strs: Vec<&str> = core_words.iter().map(|w| &core[w.range.clone()]).collect();
        if core.len() < name.len() && !word_strs.is_empty() {
            let kind = if word_strs.len() == 1 {
                FormKind::Word
            } else {
                FormKind::MultiWord
            };
            insert(&mut keys, FormKey::from_words(kind, &word_strs));
        }
        while word_strs.len() > 1 {
            let last = fold::same_value_key(word_strs[word_strs.len() - 1]);
            let is_legal_or_ve = last == "ve"
                || context::has(context::LEGAL, &last, Letters::Turkish)
                || context::has(context::LEGAL, &fold::loose(&last), Letters::Plain);
            if !is_legal_or_ve {
                break;
            }
            word_strs.pop();
            let kind = if word_strs.len() == 1 {
                FormKind::Word
            } else {
                FormKind::MultiWord
            };
            insert(&mut keys, FormKey::from_words(kind, &word_strs));
        }
        // Strip trailing trade words (e.g. `Zerkova` under `Zerkova Lojistik`).
        while word_strs.len() > 1 {
            let last = fold::same_value_key(word_strs[word_strs.len() - 1]);
            let is_trade = context::has(context::TRADES, &last, Letters::Turkish)
                || context::has(context::TRADES, &fold::loose(&last), Letters::Plain);
            if !is_trade {
                break;
            }
            word_strs.pop();
            let kind = if word_strs.len() == 1 {
                FormKind::Word
            } else {
                FormKind::MultiWord
            };
            insert(&mut keys, FormKey::from_words(kind, &word_strs));
        }
        // Single distinctive word of a two-word company with no legal/trade ending (e.g. `Maison Delorvain`).
        if alias::company(name).is_none() && words.len() == 2 {
            let last_w = fold::same_value_key(&name[words[1].range.clone()]);
            let is_trade = context::has(context::TRADES, &last_w, Letters::Turkish)
                || context::has(context::TRADES, &fold::loose(&last_w), Letters::Plain);
            if !is_trade {
                let first_raw = &name[words[0].range.clone()];
                let last_raw = &name[words[1].range.clone()];
                let first_w = fold::same_value_key(first_raw);
                if last_raw.chars().count() >= 3 && !words::is_known(&last_w, Letters::Turkish) {
                    insert(&mut keys, FormKey::new(FormKind::Word, last_raw));
                }
                if first_raw.chars().count() >= 3 && !words::is_known(&first_w, Letters::Turkish) {
                    insert(&mut keys, FormKey::new(FormKind::Word, first_raw));
                }
            }
        }
    } else {
        let raw_words: Vec<&str> = words.iter().map(|w| &name[w.range.clone()]).collect();
        let is_alpha = |w: &&str| w.chars().all(|c| c.is_alphabetic() || fold::is_silent(c));
        if !(2..=4).contains(&raw_words.len()) || !raw_words.iter().all(is_alpha) {
            return keys;
        }
        fn initial(w: &str) -> &str {
            &w[..w.chars().next().map_or(0, char::len_utf8)]
        }
        let (firsts, last_slice) = raw_words.split_at(raw_words.len() - 1);
        let last = last_slice[0];
        if initial(last) == last {
            return keys;
        }
        let initials: Vec<&str> = firsts.iter().map(|w| initial(w)).collect();
        // Multi-word forms (e.g. `Ayşe Yılmaz`, `Yılmaz Ayşe`, `AyşeYılmaz`).
        insert(
            &mut keys,
            FormKey::from_words(FormKind::MultiWord, &raw_words),
        );
        let mut reversed = vec![last];
        reversed.extend_from_slice(firsts);
        insert(
            &mut keys,
            FormKey::from_words(FormKind::MultiWord, &reversed),
        );
        if firsts.len() > 1 {
            for first in firsts.iter().filter(|f| initial(f) != **f) {
                insert(
                    &mut keys,
                    FormKey::from_words(FormKind::MultiWord, &[first, last]),
                );
                insert(
                    &mut keys,
                    FormKey::from_words(FormKind::MultiWord, &[last, first]),
                );
            }
            let mut short_first = vec![initials[0]];
            short_first.extend_from_slice(&firsts[1..]);
            short_first.push(last);
            insert(
                &mut keys,
                FormKey::from_words(FormKind::Initial, &short_first),
            );
            let mut short_others = vec![firsts[0]];
            short_others.extend_from_slice(&initials[1..]);
            short_others.push(last);
            insert(
                &mut keys,
                FormKey::from_words(FormKind::Initial, &short_others),
            );
        }
        // Standard initial forms (`A. Yılmaz`, `Yılmaz A.`).
        let mut all_inits_last = initials.clone();
        all_inits_last.push(last);
        insert(
            &mut keys,
            FormKey::from_words(FormKind::Initial, &all_inits_last),
        );
        insert(
            &mut keys,
            FormKey::from_words(FormKind::Initial, &[initials[0], last]),
        );
        let mut last_all_inits = vec![last];
        last_all_inits.extend_from_slice(&initials);
        insert(
            &mut keys,
            FormKey::from_words(FormKind::Initial, &last_all_inits),
        );
        insert(
            &mut keys,
            FormKey::from_words(FormKind::Initial, &[last, initials[0]]),
        );
        // First name + last initial (`ahmet.y`, `Ahmet Y.`). Only matches `FormKind::Initial`!
        let last_init = initial(last);
        for first in firsts.iter().filter(|f| initial(f) != **f) {
            insert(
                &mut keys,
                FormKey::from_words(FormKind::Initial, &[first, last_init]),
            );
            insert(&mut keys, FormKey::new(FormKind::Word, first));
        }
        insert(&mut keys, FormKey::new(FormKind::Word, last));
    }

    keys
}

fn form_matches(
    form: &FormKey,
    child_kind: FormKind,
    child_exact: &str,
    child_loose: &str,
    child_plain: bool,
) -> bool {
    form.kind == child_kind
        && if child_plain {
            form.loose == child_loose
        } else {
            form.exact == child_exact
        }
}

/// Folds unambiguous short forms into their unique parent entry.
/// `known_names` are already-answered names in the vault, treated as competing owners so a short
/// form fitting both a known name and a new suspect stays its own entry.
fn merge_short_forms(entries: &mut [Entry], known_names: &[String]) -> Vec<usize> {
    const VAULT_OWNER: usize = usize::MAX;
    let n = entries.len();
    let mut alive = vec![true; n];
    let exacts: Vec<String> = entries.iter().map(|e| exact_key(&e.suspect.name)).collect();
    let looses: Vec<String> = entries
        .iter()
        .map(|e| compact_key(&e.suspect.name))
        .collect();
    let word_counts: Vec<usize> = entries
        .iter()
        .map(|e| fold::words(&e.suspect.name).len())
        .collect();
    let kinds: Vec<FormKind> = entries
        .iter()
        .map(|e| child_form_kind(&e.suspect.name, e.any_initial_form))
        .collect();
    let forms: Vec<HashSet<FormKey>> = entries
        .iter()
        .map(|e| parent_forms_for(&e.suspect.name, has_legal_or_trade(e)))
        .collect();
    let known_forms: Vec<FormKey> = known_names
        .iter()
        .flat_map(|name| parent_forms_for(name, name_has_legal_or_trade(name)))
        .collect();

    // Pass 1: fold multi-word / initial sub-forms into strictly longer surviving parents
    // (handles chains like `Zerkova Lojistik` -> `Zerkova Lojistik A.Ş.`).
    loop {
        let mut merged_any = false;
        let mut order: Vec<usize> = (0..n).filter(|&i| alive[i]).collect();
        order.sort_by_key(|&i| (word_counts[i], entries[i].suspect.name.len()));
        for i in order {
            if !alive[i] {
                continue;
            }
            if kinds[i] == FormKind::Word {
                continue;
            }
            let (child_exact, child_loose) = (exacts[i].as_str(), looses[i].as_str());
            if child_loose.is_empty() {
                continue;
            }
            let child_is_company = has_legal_or_trade(&entries[i]);
            let child_plain = entries[i].all_plain;
            let mut parents = Vec::new();
            for p in 0..n {
                if p == i || !alive[p] {
                    continue;
                }
                // Never fold a multi-word person (e.g. `Can Kaya`) into a company (`Can Kaya Lojistik`).
                let parent_is_company = has_legal_or_trade(&entries[p]);
                if kinds[i] == FormKind::MultiWord && parent_is_company && !child_is_company {
                    continue;
                }
                if kinds[i] == FormKind::Initial && parent_is_company {
                    continue;
                }
                let strictly_longer = word_counts[p] > word_counts[i]
                    || (word_counts[p] == word_counts[i]
                        && kinds[p] != FormKind::Initial
                        && kinds[i] == FormKind::Initial)
                    || (word_counts[p] == word_counts[i]
                        && looses[p].len() > child_loose.len()
                        && parent_is_company);
                if strictly_longer
                    && forms[p]
                        .iter()
                        .any(|f| form_matches(f, kinds[i], child_exact, child_loose, child_plain))
                {
                    parents.push(p);
                }
            }
            // Check competing known names in the vault.
            let vault_claims = known_forms
                .iter()
                .any(|f| form_matches(f, kinds[i], child_exact, child_loose, child_plain));
            if vault_claims {
                parents.push(VAULT_OWNER);
            }
            if parents.len() == 1 && parents[0] != VAULT_OWNER {
                absorb(entries, parents[0], i);
                alive[i] = false;
                merged_any = true;
            }
        }
        if !merged_any {
            break;
        }
    }

    // Pass 2: fold remaining shorter forms (single words, initial forms, glued CamelCase)
    // into their unique surviving parent.
    let mut exact_owners: HashMap<(FormKind, &str), HashSet<usize>> = HashMap::new();
    let mut loose_owners: HashMap<(FormKind, &str), HashSet<usize>> = HashMap::new();
    for p in 0..n {
        if !alive[p] || word_counts[p] < 2 {
            continue;
        }
        for f in &forms[p] {
            exact_owners
                .entry((f.kind, f.exact.as_str()))
                .or_default()
                .insert(p);
            loose_owners
                .entry((f.kind, f.loose.as_str()))
                .or_default()
                .insert(p);
        }
    }
    for f in &known_forms {
        exact_owners
            .entry((f.kind, f.exact.as_str()))
            .or_default()
            .insert(VAULT_OWNER);
        loose_owners
            .entry((f.kind, f.loose.as_str()))
            .or_default()
            .insert(VAULT_OWNER);
    }

    for i in 0..n {
        if !alive[i] {
            continue;
        }
        if kinds[i] == FormKind::MultiWord && word_counts[i] >= 2 {
            continue;
        }
        let owners = if entries[i].all_plain {
            loose_owners.get(&(kinds[i], looses[i].as_str()))
        } else {
            exact_owners.get(&(kinds[i], exacts[i].as_str()))
        };
        let Some(owners) = owners else {
            continue;
        };
        let unique: Vec<usize> = owners
            .iter()
            .copied()
            .filter(|&p| p != i && (p == VAULT_OWNER || alive[p]))
            .collect();
        if unique.len() == 1 && unique[0] != VAULT_OWNER {
            let p = unique[0];
            if kinds[i] == FormKind::Initial && has_legal_or_trade(&entries[p]) {
                continue;
            }
            absorb(entries, p, i);
            alive[i] = false;
        }
    }

    (0..n).filter(|&i| alive[i]).collect()
}

fn absorb(entries: &mut [Entry], parent: usize, child: usize) {
    let child_name = entries[child].suspect.name.clone();
    let child_places = entries[child].suspect.places;
    let child_small = entries[child].suspect.small;
    let child_reason = entries[child].suspect.reason;
    let child_also = std::mem::take(&mut entries[child].suspect.also);
    let child_company = entries[child].any_company;
    let child_person = entries[child].any_person;

    let parent_is_company = has_legal_or_trade(&entries[parent]);
    let p = &mut entries[parent];
    let p_key = fold::same_value_key(&p.suspect.name);
    let push_unique = |also: &mut Vec<String>, s: String| {
        let sk = fold::same_value_key(&s);
        if sk != p_key && !also.iter().any(|x| fold::same_value_key(x) == sk) {
            also.push(s);
        }
    };
    push_unique(&mut p.suspect.also, child_name);
    for a in child_also {
        push_unique(&mut p.suspect.also, a);
    }
    p.suspect.places += child_places;
    p.suspect.small |= child_small;
    if child_reason < p.suspect.reason {
        p.suspect.reason = child_reason;
    }
    if parent_is_company {
        p.any_company |= child_company;
    } else {
        p.any_person |= child_person;
    }
}

fn guess_of(entry: &Entry) -> Guess {
    let name = &entry.suspect.name;
    let words = fold::words(name);

    // Company if marked as company or has a legal/trade ending.
    if has_legal_or_trade(entry) {
        return Guess::Company;
    }

    // Person if title/role/initial/signing-short context, known name, `-oğlu`, or multi-word
    // without legal/trade suffix.
    let single_word = words.len() == 1;
    let low = fold::same_value_key(name);
    if looks_like_person_full_name(name)
        || entry.any_person
        || entry.any_sign_short
        || entry.any_initial_form
        || entry.suspect.reason == Reason::Title
        || low.ends_with("oğlu")
        || (!single_word && !entry.any_company)
        || (single_word
            && (words::is_a_name(name, Letters::Turkish)
                || words::is_common_first_name(name, Letters::Turkish)
                || (name.is_ascii() && words::is_a_name(name, Letters::Plain))))
    {
        return Guess::Person;
    }

    Guess::Company
}

fn is_unlikely(entry: &Entry, protected_words: &HashSet<String>) -> bool {
    let s = &entry.suspect;
    let name = &s.name;
    if !entry.all_small_in_cased
        || !entry.all_ordinary
        || entry.any_context
        || entry.any_company
        || entry.any_person
        || entry.any_sign_short
        || entry.any_initial_form
        || name.contains(char::is_whitespace)
        || name.contains('.')
        || !s.also.is_empty()
    {
        return false;
    }
    if matches!(
        s.reason,
        Reason::Title
            | Reason::Company
            | Reason::CapitalsInARow
            | Reason::EndingAfterApostrophe
            | Reason::ShortForm
    ) {
        return false;
    }
    let folded = fold::loose(name);
    if protected_words.contains(&folded) {
        return false;
    }
    let is_month = context::has(
        context::MONTHS,
        &fold::same_value_key(name),
        Letters::Turkish,
    );
    !words::is_common_name_or_company_word(name) || is_month
}

/// Suggests `like` when an entry looks like a one-edit typing mistake of another entry.
/// Never merges anything.
fn assign_like_hints(entries: &mut [Entry], alive: &[usize]) {
    let keys: Vec<String> = entries
        .iter()
        .map(|e| fold::same_value_key(&e.suspect.name))
        .collect();
    let multi_words: Vec<Vec<String>> = entries
        .iter()
        .map(|e| {
            let name = &e.suspect.name;
            let ws = fold::words(name);
            if ws.len() <= 1 {
                Vec::new()
            } else {
                ws.into_iter()
                    .map(|w| fold::same_value_key(&name[w.range]))
                    .filter(|w| {
                        !context::has(context::LEGAL, w, Letters::Turkish)
                            && !context::has(context::TRADES, w, Letters::Turkish)
                    })
                    .collect()
            }
        })
        .collect();
    let raw_words: Vec<Vec<String>> = entries
        .iter()
        .map(|e| {
            let name = &e.suspect.name;
            fold::words(name)
                .into_iter()
                .map(|w| fold::same_value_key(&name[w.range]))
                .collect()
        })
        .collect();
    let compact: Vec<String> = entries
        .iter()
        .map(|e| {
            fold::same_value_key(&e.suspect.name)
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect()
        })
        .collect();
    let word_counts: Vec<usize> = entries
        .iter()
        .map(|e| fold::words(&e.suspect.name).len())
        .collect();

    let mut hints: Vec<(usize, String)> = Vec::new();
    for &i in alive {
        let mut best: Option<(usize, usize, Reverse<Reason>, Reverse<usize>)> = None;
        let a_chars: Vec<char> = if word_counts[i] == 1 {
            keys[i].chars().collect()
        } else {
            compact[i].chars().collect()
        };
        for &j in alive {
            if i == j {
                continue;
            }
            let matched = if word_counts[i] == 1 && word_counts[j] == 1 {
                typo_match(&a_chars, &keys[j].chars().collect::<Vec<_>>())
            } else if word_counts[i] == 1 && word_counts[j] > 1 {
                multi_words[j]
                    .iter()
                    .any(|w| typo_match(&a_chars, &w.chars().collect::<Vec<_>>()))
            } else if word_counts[i] > 1 && word_counts[i] == word_counts[j] {
                multiword_typo_match(&raw_words[i], &raw_words[j])
            } else {
                false
            };
            if !matched {
                continue;
            }
            // Prefer pointing from the less common / shorter / later entry to the stronger one.
            let ei = &entries[i];
            let ej = &entries[j];
            let i_len = if word_counts[i] == 1 {
                keys[i].chars().count()
            } else {
                compact[i].chars().count()
            };
            let j_len = if word_counts[j] == 1 {
                keys[j].chars().count()
            } else {
                compact[j].chars().count()
            };
            let j_rank = (
                ej.suspect.places,
                Reverse(ej.suspect.reason),
                Reverse(ej.order),
            );
            let i_rank = (
                ei.suspect.places,
                Reverse(ei.suspect.reason),
                Reverse(ei.order),
            );
            let valid_direction =
                j_rank > i_rank || (ej.suspect.places == ei.suspect.places && j_len > i_len);
            if !valid_direction {
                continue;
            }
            let score = (
                ej.suspect.places,
                Reverse(ej.suspect.reason),
                Reverse(ej.order),
            );
            if best.is_none_or(|b| score > (b.1, b.2, b.3)) {
                best = Some((j, score.0, score.1, score.2));
            }
        }
        if let Some((j, _, _, _)) = best {
            hints.push((i, entries[j].suspect.name.clone()));
        }
    }
    for (i, target) in hints {
        entries[i].suspect.like = Some(target);
    }
}

/// Per-word bound for multi-word names: every aligned word is equal or a one-edit
/// typo of its counterpart, and exactly one word carries the typo. Joining the
/// words first would let `Ali Kaya` look like `Ali Kara`; word by word the
/// four-letter surname change is below the typo bound.
fn multiword_typo_match(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut typos = 0;
    for (x, y) in a.iter().zip(b) {
        if x == y {
            continue;
        }
        if typo_match(
            &x.chars().collect::<Vec<_>>(),
            &y.chars().collect::<Vec<_>>(),
        ) {
            typos += 1;
        } else {
            return false;
        }
    }
    typos == 1
}

/// One changed, missing, added, or swapped letter:
/// - changed (substitution): words of 5+ letters
/// - swapped (adjacent transposition): words of 4+ letters
/// - missing/added (insertion/deletion): shorter word 4+ letters (so longer is 5+)
fn typo_match(a: &[char], b: &[char]) -> bool {
    let (la, lb) = (a.len(), b.len());
    if la.abs_diff(lb) > 1 || a == b {
        return false;
    }
    if la == lb {
        let diffs: Vec<usize> = (0..la).filter(|&k| a[k] != b[k]).collect();
        match diffs[..] {
            // Single substitution: 5+ letters.
            [_] => la >= 5,
            // Adjacent transposition (swap): 4+ letters.
            [x, y] if y == x + 1 && a[x] == b[y] && a[y] == b[x] => la >= 4,
            _ => false,
        }
    } else {
        // One missing / added letter: shorter word >= 4 letters (longer >= 5).
        if la.min(lb) < 4 {
            return false;
        }
        let (short, long) = if la < lb { (a, b) } else { (b, a) };
        let mut s = 0;
        let mut l = 0;
        let mut skipped = false;
        while s < short.len() && l < long.len() {
            if short[s] == long[l] {
                s += 1;
                l += 1;
            } else if !skipped {
                skipped = true;
                l += 1;
            } else {
                return false;
            }
        }
        true
    }
}

/// The suspects by [`fold::same_value_key`], each with the order of its first place. Nothing looser
/// joins two of them, because the user would see only one: `Aliye` is not `Ali` with an ending.
#[derive(Default)]
struct Found(HashMap<String, Entry>);

impl Found {
    fn add(&mut self, line: &str, span: FoundSpan) {
        let name = &line[span.range.clone()];
        let order = self.0.len();
        let new = || Entry {
            order,
            suspect: Suspect {
                name: name.to_owned(),
                places: 0,
                small: false,
                example: Example::of(line, span.range.clone()),
                reason: span.reason,
                guess: Guess::Company,
                unlikely: false,
                also: Vec::new(),
                like: None,
                judged: None,
            },
            all_small_in_cased: true,
            all_plain: true,
            all_ordinary: true,
            any_context: false,
            any_company: false,
            any_person: false,
            any_sign_short: false,
            any_initial_form: false,
        };
        let key = fold::same_value_key(name);
        let entry = self.0.entry(key).or_insert_with(new);
        entry.suspect.places += 1;
        entry.suspect.small |= !span.capital;
        entry.all_small_in_cased &= !span.capital && span.cased_line;
        entry.all_plain &= span.plain_letters;
        entry.all_ordinary &= span.ordinary;
        entry.any_context |= span.context_hit;
        entry.any_company |= span.company_hit;
        entry.any_person |= span.person_hit;
        entry.any_sign_short |= span.sign_short;
        entry.any_initial_form |= span.initial_form;
        if span.reason < entry.suspect.reason {
            entry.suspect.reason = span.reason;
            entry.suspect.example = Example::of(line, span.range);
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
