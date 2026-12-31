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

/// Words as Turkish writes them, and folded for a text without the Turkish letters.
struct List {
    turkish: HashSet<&'static str>,
    plain: HashSet<String>,
}

static NAMES: LazyLock<List> = LazyLock::new(|| {
    let names = words_in(include_str!("names.txt"));
    List::new(names.map(|name| name.trim_end_matches('*')))
});
static FIRST_NAMES: LazyLock<List> = LazyLock::new(|| {
    let names = words_in(include_str!("names.txt"));
    List::new(names.filter_map(|name| name.strip_suffix('*')))
});
static PLACES: LazyLock<List> = LazyLock::new(|| List::new(words_in(include_str!("places.txt"))));
static COMMON_WORDS_AS_NAMES: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| include_str!("../words.txt").split_whitespace().collect());

impl List {
    fn new(words: impl Iterator<Item = &'static str>) -> Self {
        let turkish: HashSet<_> = words.collect();
        Self {
            plain: turkish.iter().map(|word| fold::loose(word)).collect(),
            turkish,
        }
    }

    fn has(&self, word: &str, letters: Letters) -> bool {
        match letters {
            Letters::Plain => self.plain.contains(&fold::loose(word)),
            _ => small(word)
                .iter()
                .any(|word| self.turkish.contains(word.as_str())),
        }
    }

    /// `after` says which endings count, as if they stood after it.
    fn has_with_endings(&self, word: &str, after: After, letters: Letters) -> bool {
        let words = match letters {
            Letters::Plain => vec![fold::loose(word)],
            _ => small(word),
        };
        words.iter().any(|word| {
            let signs: Vec<char> = word.chars().collect();
            let mut cuts = word.char_indices().map(|(at, _)| at).enumerate().skip(2);
            self.has(word, letters)
                || cuts.any(|(count, at)| {
                    self.has(&word[..at], letters)
                        && are_endings(&signs, count, after, false, letters)
                })
        })
    }
}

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

/// Whether `word` is ordinary Turkish for guessing `harmless`. Also accepts voicing on
/// vowel-dropping `NOUN_BEFORE_VOWEL` stems such as `nakit` -> `nakd` (`nakde`, `nakdi`).
pub fn is_ordinary_for_guess(word: &str, letters: Letters) -> bool {
    if is_known(word, letters) {
        return true;
    }
    if letters != Letters::Turkish {
        return false;
    }
    small(word).iter().any(|word| {
        let signs: Vec<char> = word.chars().collect();
        let ends = word.char_indices().map(|(at, _)| at).skip(1);
        ends.enumerate().any(|(count, end)| {
            let at = count + 1;
            let stem = &word[..end];
            if !signs.get(at).copied().is_some_and(is_vowel) {
                return false;
            }
            let Some(hard) = stem.strip_suffix('d').map(|s| format!("{s}t")) else {
                return false;
            };
            let dropped_front_i = hard
                .strip_suffix('t')
                .is_some_and(|prefix| TURKISH.0.contains_key(format!("{prefix}it").as_str()));
            TURKISH.0.get(hard.as_str()).is_some_and(|kinds| {
                let front = kinds & FRONT != 0 || dropped_front_i;
                kinds & NOUN_BEFORE_VOWEL != 0
                    && are_endings(&signs, at, After::Noun, front, letters)
            })
        })
    })
}

/// Whether `word` is an ordinary word that is also a common first or company name.
pub fn is_common_name_or_company_word(word: &str) -> bool {
    let key = fold::same_value_key(word);
    COMMON_WORDS_AS_NAMES.contains(key.as_str())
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

/// Whether several people have `word`, without endings, as their name.
pub fn is_a_name(word: &str, letters: Letters) -> bool {
    NAMES.has(word, letters)
}

/// Whether `word`, without endings, is a first name so common that it is asked about in small letters
/// too.
pub fn is_common_first_name(word: &str, letters: Letters) -> bool {
    FIRST_NAMES.has(word, letters)
}

/// The same as [`is_a_name`] for a word that can have the ending of a case, such as `umuta`.
pub fn starts_with_a_name(word: &str, letters: Letters) -> bool {
    NAMES.has_with_endings(word, After::Name, letters)
}

/// Whether `word` is a place, a people or a religion that many texts name.
pub fn is_place(word: &str, letters: Letters) -> bool {
    PLACES.has_with_endings(word, After::Noun, letters)
}

/// Whether `long` can be `short` with endings of a noun. Both are in small letters, and folded for
/// [`Letters::Plain`]. It can be another word as well: `aliye` and `ali`.
pub fn adds_endings(long: &str, short: &str, letters: Letters) -> bool {
    if short.is_empty() || !long.starts_with(short) {
        return false;
    }
    let signs: Vec<char> = long.chars().collect();
    let at = short.chars().count();
    are_endings(&signs, at, After::Noun, false, letters)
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
        assert!(adds_endings("vestellden", "vestell", Letters::Turkish));
        assert!(adds_endings("vestellin", "vestell", Letters::Turkish));
        assert!(!adds_endings("vestellka", "vestell", Letters::Turkish));
    }
}
