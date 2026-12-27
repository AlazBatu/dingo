//! Two ways to compare text: one that decides whether two spellings are the same value, and a
//! looser one that only searches.

use std::ops::Range;

use icu_normalizer::properties::{CanonicalDecompositionBorrowed, Decomposed};
use icu_normalizer::ComposingNormalizerBorrowed;

/// What two spellings of one value share: the outer spaces, the capitals and the way accents are
/// stored do not count. `I` belongs to `ı` and `İ` to `i`, as in Turkish, so a name written in
/// English capitals counts as another value. That costs a pseudonym, and never joins two people.
pub fn same_value_key(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text.trim())
        .chars()
        .flat_map(turkish_lower)
        .collect()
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
fn is_silent(c: char) -> bool {
    matches!(c,
        '\u{300}'..='\u{36f}' | '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}')
}

/// The letter that a search compares: `Ş`, `ş` and `S` are all `s`, and every kind of i is `i`.
fn plain(c: char) -> impl Iterator<Item = char> {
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

/// Where the first `letters` letters of the folded `word` end in `text`.
pub fn end_of_letters(text: &str, word: &Word, letters: usize) -> usize {
    let mut seen = 0;
    let mut end = word.range.start;
    for (at, c) in text[word.range.clone()].char_indices() {
        let folded = plain(c).count();
        if seen >= letters && folded > 0 {
            break;
        }
        seen += folded;
        end = word.range.start + at + c.len_utf8();
    }
    end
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
    fn words_forget_accents_and_keep_their_place() {
        let text = "«Ays\u{327}e_YILMAZ'ın»";
        let words = words(text);
        let folded: Vec<_> = words.iter().map(|word| word.folded.as_str()).collect();
        assert_eq!(folded, ["ayse", "yilmaz", "in"]);
        assert_eq!(&text[words[0].range.clone()], "Ays\u{327}e");
        assert_eq!(end_of_letters(text, &words[0], 3), "«Ays\u{327}".len());
    }
}
