//! The rule that says where the letters of a known value are the value, and where they can be a part
//! of an ordinary word: a value with [`LONG`] letters or more counts wherever its letters stand, a
//! shorter one only where no letters of another word touch it.
//!
//! In 70,000 words of ordinary Turkish, 187 usual names of people and companies stood inside other
//! words 1,230 times per 100,000 words when they have four letters, 507 times with five and 14
//! times with six, and most of those 14 were the name itself, as in `Karacabey`.

use std::sync::LazyLock;

use regex::Regex;

use crate::fold::{self, is_silent};

/// Letters and digits that make a value too long to be there by chance.
const LONG: usize = 6;
/// The same for a value of digits only. Shorter numbers are in other numbers all the time.
const LONG_NUMBER: usize = 10;

/// Whether folded `letters` count wherever they stand.
pub fn is_long(letters: &str) -> bool {
    let least = if is_number(letters) {
        LONG_NUMBER
    } else {
        LONG
    };
    letters.chars().count() >= least
}

pub fn is_number(letters: &str) -> bool {
    letters.bytes().all(|byte| byte.is_ascii_digit())
}

/// What the signs on both sides of a place in a text are to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    /// A sign, a change between letters and digits, or one of the capitals, as in `TelAli`.
    Apart,
    /// Two letters of one word.
    Word,
    /// Two digits of one number.
    Number,
}

pub fn touch(text: &str, at: usize) -> Touch {
    let mut before = text[..at].chars().rev().filter(|c| !is_silent(*c));
    let after = text[at..].chars().find(|c| !is_silent(*c));
    let (Some(last), Some(next)) = (before.next(), after) else {
        return Touch::Apart;
    };
    if last.is_numeric() && next.is_numeric() {
        return Touch::Number;
    }
    if !last.is_alphabetic() || !next.is_alphabetic() {
        return Touch::Apart;
    }
    // `TELefon` changes after its capitals, `Telefon` only starts with one.
    let mut after_capitals = || before.next().is_some_and(char::is_uppercase);
    let changes = last.is_lowercase() && next.is_uppercase()
        || last.is_uppercase() && next.is_lowercase() && after_capitals();
    if changes {
        Touch::Apart
    } else {
        Touch::Word
    }
}

/// Turkish endings without accents, for names that are written without an apostrophe.
static ENDING: LazyLock<Regex> = LazyLock::new(|| {
    let endings = r"^(?:[yns]?[aeiu]|[nd]?[dt][ae]n?|[yns]?[iu][nm]|y?l[ae]|l[ae]r|l[iu]k?|c[aeiu]|ki|[dt][iu]r|[iu]m[iu]z|gil|s[iu]z){1,4}$";
    Regex::new(endings).expect("the pattern is constant")
});

/// Signs that are read after a name. No ending is longer, and a word can have a million.
const REST: usize = 40;

/// The rest of the word that has a letter before `at`, or the start of it when it is long.
pub fn rest_of_word(text: &str, at: usize) -> &str {
    let rest = &text[at..];
    let end = rest
        .char_indices()
        .take(REST)
        .find(|(_, c)| !fold::in_word(*c));
    let end = end.or_else(|| rest.char_indices().nth(REST));
    &rest[..end.map_or(rest.len(), |(end, _)| end)]
}

/// Whether `rest`, which touches the end of a name, is only a Turkish ending.
pub fn is_ending(rest: &str) -> bool {
    rest.chars().count() < REST && ENDING.is_match(&fold::loose(rest))
}

/// Whether the word that has a letter before `at` ends there or goes on with a Turkish ending.
pub fn ends_word(text: &str, at: usize) -> bool {
    touch(text, at) == Touch::Apart || is_ending(rest_of_word(text, at))
}

/// Whether what stands between two digits leaves them one number, as in `45.000` or `212 - 34`.
pub fn joins_digits(between: &str) -> bool {
    let known = |c: char| ".,-/'\u{2019} \u{a0}\u{202f}".contains(c) || is_silent(c);
    between.chars().count() <= 3 && between.chars().all(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_of_one_word_are_not_apart() {
        for (text, wanted) in [
            ("|Ali", Touch::Apart),
            ("Tel|Ali", Touch::Apart),
            ("TEL|ali", Touch::Apart),
            ("ALİ|nin", Touch::Apart),
            ("7|Ali", Touch::Apart),
            ("Ali|7", Touch::Apart),
            ("Ali|_x", Touch::Apart),
            ("K|alite", Touch::Word),
            ("k|alite", Touch::Word),
            ("K|ALİTE", Touch::Word),
            ("k\u{ad}|alite", Touch::Word),
            ("s\u{327}|ali", Touch::Word),
            ("14|5", Touch::Number),
            ("14|.5", Touch::Apart),
        ] {
            let at = text.find('|').unwrap();
            assert_eq!(touch(&text.replace('|', ""), at), wanted, "{text}");
        }
    }
}
