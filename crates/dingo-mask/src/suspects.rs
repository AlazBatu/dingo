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

use crate::pseudonym::{Labels, COMPANY, PERSON};
use crate::{alias, fold};
use endings::Letters;
use line::{FoundSpan, Line};

/// What the engine takes a suspect for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Guess {
    Person,
    Company,
    Harmless,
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
    /// What the engine takes it for.
    pub guess: Guess,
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
}

impl<'a> Listing<'a> {
    pub fn new<'b>(own_labels: impl Iterator<Item = &'b str>, harmless: &'a Harmless) -> Self {
        Self {
            labels: Labels::new(own_labels),
            harmless,
            found: Found::default(),
            known_words: HashSet::new(),
        }
    }

    /// Adds words of names already known to the vault so they are never guessed `harmless`.
    pub fn add_known_words<'b>(&mut self, names: impl IntoIterator<Item = &'b str>) {
        for name in names {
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
        let alive = merge_short_forms(&mut entries);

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

        // 3. Assign `guess` to each surviving entry.
        for &idx in &alive {
            entries[idx].suspect.guess = guess_of(&entries[idx], &protected_words);
        }

        // 4. Compute `like` typo hints across surviving entries (never merges).
        assign_like_hints(&mut entries, &alive);

        // 5. Sort in existing priority order.
        let keep: HashSet<usize> = alive.into_iter().collect();
        let mut all: Vec<Entry> = entries
            .into_iter()
            .enumerate()
            .filter_map(|(i, e)| keep.contains(&i).then_some(e))
            .collect();
        all.sort_by_key(|e| (e.suspect.reason, Reverse(e.suspect.places), e.order));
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

fn compact_key(text: &str) -> String {
    fold::loose(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn is_multi_word(name: &str) -> bool {
    fold::words(name).len() > 1
}

fn has_legal_or_trade(entry: &Entry) -> bool {
    if entry.any_company || entry.suspect.reason == Reason::Company {
        return true;
    }
    if alias::company(&entry.suspect.name).is_some() {
        return true;
    }
    let words = fold::words(&entry.suspect.name);
    if words.len() > 1 {
        let last = fold::same_value_key(&entry.suspect.name[words[words.len() - 1].range.clone()]);
        return context::has(context::TRADES, &last, Letters::Turkish)
            || context::has(context::LEGAL, &last, Letters::Turkish);
    }
    false
}

/// Short forms (folded compact keys) that belong to a multi-word entry.
fn parent_forms(entry: &Entry) -> HashSet<String> {
    let mut keys = HashSet::new();
    let name = &entry.suspect.name;
    let words = fold::words(name);
    if words.len() < 2 {
        return keys;
    }
    let self_key = compact_key(name);
    let is_company = has_legal_or_trade(entry);

    if is_company {
        // Core from `alias::forms` (strips legal endings like A.Ş., Ltd. Şti.).
        for (form, _) in alias::forms(name, COMPANY) {
            if form != self_key && form.chars().count() >= 2 {
                keys.insert(form);
            }
        }
        // Strip trailing legal words (via `alias::company`), then trailing trade words.
        let core = alias::company(name).map(|(core, _)| core).unwrap_or(name);
        let core_words = fold::words(core);
        let mut word_strs: Vec<&str> = core_words.iter().map(|w| &core[w.range.clone()]).collect();
        if core.len() < name.len() && !word_strs.is_empty() {
            let k: String = word_strs.iter().map(|w| fold::loose(w)).collect();
            if k != self_key && k.chars().count() >= 2 {
                keys.insert(k);
            }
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
            let k: String = word_strs.iter().map(|w| fold::loose(w)).collect();
            if k != self_key && k.chars().count() >= 2 {
                keys.insert(k);
            }
        }
        // Strip trailing trade words (e.g. `Zerkova` under `Zerkova Lojistik`, `Morvadi` under `Morvadi Tekstil`).
        while word_strs.len() > 1 {
            let last = fold::same_value_key(word_strs[word_strs.len() - 1]);
            let is_trade = context::has(context::TRADES, &last, Letters::Turkish)
                || context::has(context::TRADES, &fold::loose(&last), Letters::Plain);
            if !is_trade {
                break;
            }
            word_strs.pop();
            let k: String = word_strs.iter().map(|w| fold::loose(w)).collect();
            if k != self_key && k.chars().count() >= 2 {
                keys.insert(k);
            }
        }
        // Single distinctive word of a two-word company with no legal/trade ending (e.g. `Maison Delorvain`).
        if alias::company(name).is_none() && words.len() == 2 {
            let last_w = fold::same_value_key(&name[words[1].range.clone()]);
            let is_trade = context::has(context::TRADES, &last_w, Letters::Turkish)
                || context::has(context::TRADES, &fold::loose(&last_w), Letters::Plain);
            if !is_trade {
                let first_k = compact_key(&name[words[0].range.clone()]);
                let last_k = compact_key(&name[words[1].range.clone()]);
                if last_k.chars().count() >= 3 && !words::is_known(&last_w, Letters::Turkish) {
                    keys.insert(last_k);
                }
                let first_w = fold::same_value_key(&name[words[0].range.clone()]);
                if first_k.chars().count() >= 3 && !words::is_known(&first_w, Letters::Turkish) {
                    keys.insert(first_k);
                }
            }
        }
    } else {
        // Person forms via `alias::forms`.
        for (form, _) in alias::forms(name, PERSON) {
            if form != self_key && form.chars().count() >= 2 {
                keys.insert(form);
            }
        }
        // Also support `ahmet.y` / `Ahmet Y.` (first name + last initial).
        let raw_words: Vec<&str> = words.iter().map(|w| &name[w.range.clone()]).collect();
        if raw_words.len() >= 2 {
            let last = raw_words[raw_words.len() - 1];
            let last_is_full = last.chars().count() > 1;
            if last_is_full {
                let last_init = fold::loose(last).chars().next();
                if let Some(li) = last_init {
                    for first in &raw_words[..raw_words.len() - 1] {
                        if first.chars().count() > 1 {
                            let fk = fold::loose(first);
                            keys.insert(format!("{fk}{li}"));
                        }
                    }
                }
            }
        }
    }

    keys
}

/// Folds unambiguous short forms into their unique parent entry.
/// Returns indices of surviving entries.
fn merge_short_forms(entries: &mut [Entry]) -> Vec<usize> {
    let n = entries.len();
    let mut alive = vec![true; n];
    let keys: Vec<String> = entries
        .iter()
        .map(|e| compact_key(&e.suspect.name))
        .collect();
    let word_counts: Vec<usize> = entries
        .iter()
        .map(|e| fold::words(&e.suspect.name).len())
        .collect();
    let has_dot_initial: Vec<bool> = entries
        .iter()
        .map(|e| e.any_initial_form || e.suspect.name.contains('.'))
        .collect();
    let forms: Vec<HashSet<String>> = entries.iter().map(parent_forms).collect();

    // Pass 1: fold multi-word / longer sub-forms into strictly longer surviving parents
    // (handles chains like `Zerkova Lojistik` -> `Zerkova Lojistik A.Ş.`).
    loop {
        let mut merged_any = false;
        // Order candidates longest-first so top-level entries stay alive.
        let mut order: Vec<usize> = (0..n).filter(|&i| alive[i]).collect();
        order.sort_by_key(|&i| (word_counts[i], entries[i].suspect.name.len()));
        for i in order {
            if !alive[i] {
                continue;
            }
            // Only fold multi-word or initial-dotted forms in pass 1.
            if word_counts[i] < 2 && !has_dot_initial[i] {
                continue;
            }
            let child_key = &keys[i];
            if child_key.is_empty() {
                continue;
            }
            let mut parents = Vec::new();
            for p in 0..n {
                if p == i || !alive[p] {
                    continue;
                }
                let strictly_longer = word_counts[p] > word_counts[i]
                    || (word_counts[p] == word_counts[i]
                        && !has_dot_initial[p]
                        && has_dot_initial[i])
                    || (word_counts[p] == word_counts[i]
                        && keys[p].len() > child_key.len()
                        && has_legal_or_trade(&entries[p]));
                if strictly_longer && forms[p].contains(child_key) {
                    parents.push(p);
                }
            }
            if parents.len() == 1 {
                absorb(entries, parents[0], i);
                alive[i] = false;
                merged_any = true;
            }
        }
        if !merged_any {
            break;
        }
    }

    // Pass 2: fold remaining shorter forms (e.g. `Hakan`, `Terzioğlu`, `Zerkova`, `ahmet.y`,
    // `AyşeYılmaz`) into their unique surviving parent.
    let mut form_owners: HashMap<&str, Vec<usize>> = HashMap::new();
    for p in 0..n {
        if !alive[p] || word_counts[p] < 2 {
            continue;
        }
        for f in &forms[p] {
            form_owners.entry(f.as_str()).or_default().push(p);
        }
    }

    for i in 0..n {
        if !alive[i] {
            continue;
        }
        // Don't fold a full multi-word entry into another one here.
        if word_counts[i] >= 2 && !has_dot_initial[i] {
            continue;
        }
        let child_key = keys[i].as_str();
        let Some(owners) = form_owners.get(child_key) else {
            continue;
        };
        let unique: Vec<usize> = owners
            .iter()
            .copied()
            .filter(|&p| p != i && alive[p])
            .collect();
        if unique.len() == 1 {
            absorb(entries, unique[0], i);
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
    p.any_company |= child_company;
    p.any_person |= child_person;
}

fn guess_of(entry: &Entry, protected_words: &HashSet<String>) -> Guess {
    let name = &entry.suspect.name;
    let words = fold::words(name);

    // Company if marked as company or has a legal/trade ending.
    if has_legal_or_trade(entry) {
        return Guess::Company;
    }

    // Harmless ONLY for a strictly lowercase ordinary word unlikely to be a name, in a text
    // that otherwise uses capitals properly, not part of any known/suspected name or context.
    if can_be_harmless(entry, protected_words) {
        return Guess::Harmless;
    }

    // Person if title/role/initial/signing-short context, known name, `-oğlu`, or multi-word
    // without legal/trade suffix.
    let single_word = words.len() == 1;
    let low = fold::same_value_key(name);
    if entry.any_person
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

fn can_be_harmless(entry: &Entry, protected_words: &HashSet<String>) -> bool {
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
                typo_match(&a_chars, &compact[j].chars().collect::<Vec<_>>())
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
                also: Vec::new(),
                like: None,
                judged: None,
            },
            all_small_in_cased: true,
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
