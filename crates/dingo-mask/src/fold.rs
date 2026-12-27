//! Ways to compare text, from the strictest to the one that only searches.

use std::ops::Range;

use icu_normalizer::properties::{CanonicalDecompositionBorrowed, Decomposed};
use icu_normalizer::ComposingNormalizerBorrowed;

/// What does not count in names that programs give, and in values of few letters: the outer spaces,
/// the capitals and the way accents are stored. `I` belongs to `ı` and `İ` to `i`, as in Turkish.
pub fn same_value_key(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text.trim())
        .chars()
        .flat_map(turkish_lower)
        .collect()
}

/// What all spellings of one value share: `Ayşe Yılmaz`, `AYSE YILMAZ` and `ayse.yilmaz`. Accents
/// do not count, nor which signs stand between two words. A sign that can tell two values apart
/// stays: `A+` and `A-`, `R&D` and `RD`, `1.5` and `15`, and every sign of an e-mail address.
pub fn identity_key(value: &str) -> String {
    let value = value.trim();
    if value.contains('@') {
        return loose(value);
    }
    if value.chars().filter(|c| c.is_alphabetic()).count() < 3 {
        return same_value_key(value);
    }
    let mut key = String::new();
    let mut between = String::new();
    let mut last = None;
    let mut rest = value.chars().peekable();
    while let Some(c) = rest.next() {
        if is_silent(c) {
            continue;
        }
        if !c.is_alphanumeric() {
            // `A-`, and `-1` where no number stands before it.
            let is_minus = c == '-'
                && match rest.peek() {
                    Some(next) => next.is_numeric() && (last.is_none() || !between.is_empty()),
                    None => true,
                };
            if is_minus || !separates(c) {
                key.extend(plain(c));
                between.clear();
                last = None;
            } else {
                between.push(if c.is_whitespace() { ' ' } else { c });
            }
            continue;
        }
        let in_number = last.is_some_and(char::is_numeric) && c.is_numeric();
        if in_number {
            key.push_str(&between);
        } else if !between.is_empty() && last.is_some() {
            key.push(' ');
        }
        between.clear();
        key.extend(plain(c));
        last = Some(c);
    }
    key
}

/// Whether a sign only stands between words.
fn separates(c: char) -> bool {
    c.is_whitespace() || ".,-_/\\'\u{2019}\"\u{201c}\u{201d}\u{2013}\u{2014}()[]*:;|".contains(c)
}

/// `Ayşe Yılmaz` for `AyşeYılmaz`, or nothing when no word is glued to another one.
pub fn unglued(value: &str) -> Option<String> {
    let mut apart = String::new();
    let mut last = None::<char>;
    for c in value.chars() {
        if last.is_some_and(char::is_lowercase) && c.is_uppercase() {
            apart.push(' ');
        }
        apart.push(c);
        last = Some(c).filter(|c| !is_silent(*c)).or(last);
    }
    (apart.len() > value.len()).then_some(apart)
}

fn turkish_lower(c: char) -> impl Iterator<Item = char> {
    let c = match c {
        'I' => 'ı',
        'İ' => 'i',
        other => other,
    };
    c.to_lowercase()
}

/// A run of letters and digits, without accents and capitals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub folded: String,
    pub range: Range<usize>,
}

/// Marks that belong to the letter before them, and signs that nobody sees inside a word.
pub fn is_silent(c: char) -> bool {
    matches!(c,
        '\u{300}'..='\u{36f}' | '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}')
}

/// The letter that a search compares: `Ş`, `ş` and `S` are all `s`, and every kind of i is `i`.
pub fn plain(c: char) -> impl Iterator<Item = char> {
    let c = match c {
        'ı' | 'I' | 'İ' => 'i',
        other => base_letter(other),
    };
    c.to_lowercase().filter(|c| !is_silent(*c))
}

fn base_letter(mut c: char) -> char {
    if c.is_ascii() {
        return c;
    }
    let table = CanonicalDecompositionBorrowed::new();
    loop {
        match table.decompose(c) {
            Decomposed::Expansion(base, _) | Decomposed::Singleton(base) => c = base,
            Decomposed::Default => return c,
        }
    }
}

/// Whether `c` can be a part of a [`Word`].
pub fn in_word(c: char) -> bool {
    c.is_alphanumeric() || is_silent(c)
}

pub fn words(text: &str) -> Vec<Word> {
    let mut found: Vec<Word> = Vec::new();
    let mut open = false;
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        if c.is_alphanumeric() {
            if !open {
                found.push(Word {
                    folded: String::new(),
                    range: at..end,
                });
                open = true;
            }
        } else if !(open && is_silent(c)) {
            open = false;
            continue;
        }
        if let Some(word) = found.last_mut() {
            word.folded.extend(plain(c));
            word.range.end = end;
        }
    }
    found
}

/// `text` without accents and capitals, for the comparison of labels and headings.
pub fn loose(text: &str) -> String {
    text.chars().flat_map(plain).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_value_share_a_key_and_turkish_i_does_not_join_two() {
        for other in ["  AYŞE YILMAZ ", "ayşe yılmaz", "Ays\u{327}e Yılmaz\u{a0}"] {
            assert_eq!(same_value_key(other), same_value_key("Ayşe Yılmaz"));
        }
        assert_eq!(same_value_key("İPEK IŞIK"), same_value_key("ipek ışık"));
        assert_ne!(same_value_key("Kadir"), same_value_key("Kadır"));
        assert_ne!(same_value_key("Isık"), same_value_key("Işık"));
        assert_ne!(
            same_value_key("Ayşe  Yılmaz"),
            same_value_key("Ayşe Yılmaz")
        );
    }

    #[test]
    fn an_identity_forgets_accents_and_the_signs_between_words() {
        let same = identity_key("Ayşe Yılmaz");
        for other in [
            "AYSE YILMAZ",
            " ayse.yilmaz",
            "Ayşe -- YILMAZ",
            "(Ayşe) Yılmaz",
        ] {
            assert_eq!(identity_key(other), same, "{other}");
        }
        assert_eq!(identity_key("Kadır"), identity_key("KADİR"));
        for (one, other) in [
            ("Ürün A+", "Ürün A-"),
            ("Ürün A-", "Ürün A"),
            ("Depo 1.5", "Depo 15"),
            ("Depo 1.5", "Depo 1-5"),
            ("Depo -1", "Depo 1"),
            ("Can Er", "Caner"),
            ("a.yse@ornek.com", "ayse@ornek.com"),
            ("45.000", "45000"),
        ] {
            assert_ne!(identity_key(one), identity_key(other), "{one} {other}");
        }
        assert_eq!(unglued("AyşeYılmaz").as_deref(), Some("Ayşe Yılmaz"));
        assert_eq!(unglued("AYŞE Yılmaz"), None);
    }

    #[test]
    fn words_forget_accents_and_keep_their_place() {
        let text = "«Ays\u{327}e_YILMAZ'ın»";
        let words = words(text);
        let folded: Vec<_> = words.iter().map(|word| word.folded.as_str()).collect();
        assert_eq!(folded, ["ayse", "yilmaz", "in"]);
        assert_eq!(&text[words[0].range.clone()], "Ays\u{327}e");
    }
}
