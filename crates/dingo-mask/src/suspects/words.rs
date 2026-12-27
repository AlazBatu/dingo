//! Which words are ordinary Turkish, with any of their endings.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use super::endings::{are_endings, is_vowel, After, Letters};
use crate::fold;

const NOUN: u8 = 1;
const VERB: u8 = 2;
/// Takes no endings but those of `to be`: `gibi`, `gibidir`.
const ALONE: u8 = 4;
/// Ends in the possessive already.
const THEIRS: u8 = 8;
/// Takes the endings of a front vowel.
const FRONT: u8 = 16;
/// The stem that a noun or a verb has only before a vowel.
const NOUN_BEFORE_VOWEL: u8 = 32;
const VERB_BEFORE_VOWEL: u8 = 64;

/// Roots, and the stems that they have before a vowel.
struct Roots(HashMap<Cow<'static, str>, u8>);

static TURKISH: LazyLock<Roots> = LazyLock::new(|| {
    let mut roots = Roots(HashMap::with_capacity(45_000));
    for list in [include_str!("turkish.txt"), include_str!("more_words.txt")] {
        list.lines().for_each(|line| roots.add(line));
    }
    words_in(include_str!("places.txt")).for_each(|place| roots.add(place));
    roots
});

static PLAIN: LazyLock<Roots> = LazyLock::new(|| {
    let mut roots = Roots(HashMap::with_capacity(TURKISH.0.len()));
    for (root, kinds) in &TURKISH.0 {
        *roots.0.entry(fold::loose(root).into()).or_default() |= kinds;
    }
    roots
});

static ALSO_NAMES: LazyLock<HashSet<&str>> =
    LazyLock::new(|| words_in(include_str!("also_names.txt")).collect());

static PLACES: LazyLock<HashSet<&str>> =
    LazyLock::new(|| words_in(include_str!("places.txt")).collect());

fn words_in(list: &'static str) -> impl Iterator<Item = &'static str> {
    let lines = list.lines().filter(|line| !line.starts_with('#'));
    lines.flat_map(str::split_whitespace)
}

impl Roots {
    /// Reads a line as `make_list.py` writes it.
    fn add(&mut self, line: &'static str) {
        if line.is_empty() || line.starts_with('#') {
            return;
        }
        let (root, other) = line.split_once(' ').unwrap_or((line, ""));
        let stem = root.trim_end_matches(['-', '.', '~', '^', '+']);
        let has = |sign| root[stem.len()..].contains(sign);
        let front = if has('^') { FRONT } else { 0 };
        let (kind, before_vowel) = match () {
            () if has('-') => (VERB, VERB_BEFORE_VOWEL),
            () if has('.') => (ALONE, 0),
            () if has('+') => (THEIRS, 0),
            () => (NOUN, NOUN_BEFORE_VOWEL),
        };
        self.join(Cow::Borrowed(stem), kind | front);
        if has('~') {
            self.join(Cow::Owned(soften(stem)), before_vowel | front);
        }
        if !other.is_empty() {
            self.join(Cow::Borrowed(other), before_vowel | front);
        }
    }

    fn join(&mut self, stem: Cow<'static, str>, kinds: u8) {
        *self.0.entry(stem).or_default() |= kinds;
    }

    /// Whether `word`, in small letters, is a root with endings that can follow it.
    fn know(&self, word: &str, letters: Letters) -> bool {
        let signs: Vec<char> = word.chars().collect();
        let ends = word.char_indices().map(|(at, _)| at).skip(1);
        ends.chain([word.len()]).enumerate().any(|(count, end)| {
            let at = count + 1;
            self.has(&word[..end], &signs, at, letters)
                || self.has_progressive(&word[..end], &signs, at, letters)
        })
    }

    fn has(&self, stem: &str, word: &[char], at: usize, letters: Letters) -> bool {
        let Some(&kinds) = self.0.get(stem) else {
            return false;
        };
        let next = word.get(at).copied();
        let before_vowel = next.is_some_and(is_vowel);
        let follows = |after| are_endings(word, at, after, kinds & FRONT != 0, letters);
        kinds & ALONE != 0 && follows(After::Case)
            || kinds & NOUN != 0 && follows(After::Noun)
            || kinds & VERB != 0 && follows(After::Verb)
            || kinds & THEIRS != 0 && follows(After::Theirs)
            || kinds & NOUN_BEFORE_VOWEL != 0 && before_vowel && follows(After::Noun)
            || kinds & VERB_BEFORE_VOWEL != 0 && before_vowel && follows(After::Verb)
    }

    /// `bekliyor`: the last vowel of `bekle` is lost.
    fn has_progressive(&self, stem: &str, word: &[char], at: usize, letters: Letters) -> bool {
        matches!(word[at..], [_, 'y', 'o', 'r', ..])
            && are_endings(word, at, After::Verb, false, letters)
            && ["a", "e"].iter().any(|vowel| {
                let kinds = self.0.get([stem, vowel].concat().as_str());
                kinds.is_some_and(|kinds| kinds & VERB != 0)
            })
    }
}

fn soften(stem: &str) -> String {
    let mut signs: Vec<char> = stem.chars().collect();
    let after_n = signs.len() > 1 && signs[signs.len() - 2] == 'n';
    if let Some(last) = signs.last_mut() {
        *last = match *last {
            'p' => 'b',
            'ç' => 'c',
            't' => 'd',
            'k' if after_n => 'g',
            'k' | 'g' => 'ğ',
            other => other,
        };
    }
    signs.into_iter().collect()
}

/// `word` in small letters, in the ways it can be meant: `FINANS` is `finans` too, although a
/// Turkish `I` is an `ı`.
fn small(word: &str) -> Vec<String> {
    let without_hats = |word: String| word.replace('â', "a").replace('î', "i").replace('û', "u");
    let mut small = vec![without_hats(fold::same_value_key(word))];
    if word.is_ascii() && word.contains('I') {
        small.push(word.to_ascii_lowercase());
    }
    small
}

/// Whether `word` is ordinary Turkish. The capitals do not count.
pub fn is_known(word: &str, letters: Letters) -> bool {
    match letters {
        Letters::Turkish => small(word).iter().any(|word| TURKISH.know(word, letters)),
        Letters::Plain => PLAIN.know(&fold::loose(word), letters),
        Letters::English => true,
    }
}

/// Whether `word` is a root without endings, such as `müşteri`.
pub fn is_root(word: &str) -> bool {
    let has = |word: &String| {
        TURKISH
            .0
            .get(word.as_str())
            .is_some_and(|kinds| kinds & NOUN != 0)
    };
    small(word).iter().any(has)
}

/// Whether `word`, without endings, is an ordinary word and the name of many people.
pub fn is_also_a_name(word: &str) -> bool {
    small(word)
        .iter()
        .any(|word| ALSO_NAMES.contains(word.as_str()))
}

/// The same for a word that can have endings, such as `umuta`.
pub fn starts_with_a_name(word: &str) -> bool {
    has_with_endings(&ALSO_NAMES, word)
}

/// Whether `word` is a place, a people or a religion that many texts name.
pub fn is_place(word: &str) -> bool {
    has_with_endings(&PLACES, word)
}

fn has_with_endings(list: &HashSet<&str>, word: &str) -> bool {
    small(word).iter().any(|word| {
        let mut cuts = word.char_indices().map(|(at, _)| at).skip(2);
        list.contains(word.as_str())
            || cuts.any(|at| list.contains(&word[..at]) && adds_endings(word, &word[..at]))
    })
}

/// Whether `long` is `short` with endings of a noun. Both are in small letters.
pub fn adds_endings(long: &str, short: &str) -> bool {
    if short.is_empty() || !long.starts_with(short) {
        return false;
    }
    let signs: Vec<char> = long.chars().collect();
    let at = short.chars().count();
    are_endings(&signs, at, After::Noun, false, Letters::Turkish)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(word: &str) -> bool {
        is_known(word, Letters::Turkish)
    }

    #[test]
    fn words_are_known_with_their_endings() {
        for word in "kitap kitabı kitaplarımızdakilerden müşterilerimizin şirketinin burnunu hakkı \
            saatleri rengini balköpüğünü geliyorum bekliyorlardı anlıyor oynuyor gitmeyeceğiz \
            gidiyor edilmiştir yapılabilecek ayrılmaktadır satılamadığından gelmezse söylüyor \
            suyu bunun onlardan mıdır diyor herkesin gözlükçülük güvenliği FATURALARI İŞLEMLERİ \
            FINANS hazırlanıyor ödenmemiş kârlılık olduğunu gelirken yapıp alarak \
            olmayabilir gerçekleştirilebilmesi bilinirliğini gibidir kimlere sürdürülebilirlik"
            .split_whitespace()
        {
            assert!(known(word), "{word}");
        }
    }

    #[test]
    fn a_name_or_a_typing_error_is_no_word_with_endings() {
        for word in "vestell yılmazz yilmazz ayşeyılmaz mehmett hüseyn arcelk ahmet kurtt \
            kitabda kitaplerde gelmışti evdan şirketinnin"
            .split_whitespace()
        {
            assert!(!known(word), "{word}");
        }
    }

    #[test]
    fn a_text_without_turkish_letters_is_read_as_one() {
        for word in [
            "musteri",
            "siparisleri",
            "gonderdigi",
            "odemeyi",
            "ISLEMLERI",
        ] {
            assert!(is_known(word, Letters::Plain), "{word}");
            assert!(!known(word), "{word}");
        }
        assert!(!is_known("vestell", Letters::Plain));
    }

    #[test]
    fn an_ending_after_a_name_is_found() {
        assert!(adds_endings("vestellden", "vestell"));
        assert!(adds_endings("vestellin", "vestell"));
        assert!(!adds_endings("vestellka", "vestell"));
    }
}
