//! Finds real values in free text: first those that the vault knows, then patterns.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::fold::{self, Word};
use crate::pseudonym::{EMAIL, IBAN, PHONE, TCKN};

/// A part of a text that must not stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub label: String,
}

struct Known {
    words: Vec<String>,
    /// What stands before the first word and after the last, such as the last point of `A.Ş.`
    before: String,
    after: String,
    label: String,
}

/// The values of a vault, ready for a search that forgives capitals, accents, the signs between
/// words and Turkish endings.
#[derive(Default)]
pub struct Finder {
    known: Vec<Known>,
    by_first_word: HashMap<String, Vec<usize>>,
}

/// Most signs between two words of one name.
const GAP: usize = 4;

impl Finder {
    /// Whether the value can be searched for. A short one would be found everywhere.
    pub fn add(&mut self, value: &str, label: &str) -> bool {
        let words = fold::words(value);
        let letters: String = words.iter().map(|word| word.folded.as_str()).collect();
        let least = if letters.bytes().all(|byte| byte.is_ascii_digit()) {
            5
        } else {
            3
        };
        let (Some(first), Some(last)) = (words.first(), words.last()) else {
            return false;
        };
        if letters.chars().count() < least {
            return false;
        }
        let entry = self.by_first_word.entry(first.folded.clone());
        entry.or_default().push(self.known.len());
        self.known.push(Known {
            before: value[..first.range.start].to_owned(),
            after: value[last.range.end..].to_owned(),
            words: words.into_iter().map(|word| word.folded).collect(),
            label: label.to_owned(),
        });
        true
    }

    /// Parts of `text` that are a known value, in order and without overlap.
    pub fn find(&self, text: &str) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        if self.known.is_empty() {
            return spans;
        }
        let words = fold::words(text);
        let mut at = 0;
        while at < words.len() {
            let found = self
                .candidates(&words[at].folded)
                .filter_map(|known| Some((matches(known, text, &words[at..])?, known)))
                .max_by_key(|((range, _), _)| range.end);
            if let Some(((range, count), known)) = found {
                spans.push(Span {
                    range,
                    label: known.label.clone(),
                });
                at += count;
            } else {
                at += 1;
            }
        }
        spans
    }

    fn candidates<'a>(&'a self, word: &'a str) -> impl Iterator<Item = &'a Known> {
        // The first word is also the last one of a name with one word, and can have an ending.
        let ends = word.char_indices().map(|(at, c)| at + c.len_utf8());
        let starts = ends.map(|end| &word[..end]);
        let hard = starts
            .clone()
            .filter_map(|start| harden(start).map(std::borrow::Cow::Owned));
        starts
            .map(std::borrow::Cow::Borrowed)
            .chain(hard)
            .filter_map(|start| self.by_first_word.get(start.as_ref()))
            .flatten()
            .map(|&at| &self.known[at])
    }
}

/// The range of `known` at the start of `words`, and how many words it takes.
fn matches(known: &Known, text: &str, words: &[Word]) -> Option<(Range<usize>, usize)> {
    let words = words.get(..known.words.len())?;
    let gaps = words
        .windows(2)
        .all(|pair| text[pair[0].range.end..pair[1].range.start].chars().count() <= GAP);
    let (last, first) = words.split_last()?;
    let (known_last, known_first) = known.words.split_last()?;
    let same = first
        .iter()
        .zip(known_first)
        .all(|(word, known)| word.folded == *known);
    if !gaps || !same {
        return None;
    }
    let letters = known_last.chars().count();
    let mut end = fold::end_of_letters(text, last, letters);
    if last.folded != *known_last {
        let start: String = last.folded.chars().take(letters).collect();
        let ending = &last.folded[start.len()..];
        let softened = harden(&start).as_ref() == Some(known_last)
            && ending.starts_with(['a', 'e', 'i', 'o', 'u']);
        if letters < 3 || !(start == *known_last || softened) || !ENDING.is_match(ending) {
            return None;
        }
    } else if text[end..].starts_with(&known.after) {
        end += known.after.len();
    }
    let mut start = words[0].range.start;
    if text[..start].ends_with(&known.before) {
        start -= known.before.len();
    }
    Some((start..end, words.len()))
}

/// `Arçeliğ` in `Arçeliği` is `Arçelik`: the last letter is soft before a vowel.
fn harden(start: &str) -> Option<String> {
    let hard = match start.chars().last()? {
        'g' => 'k',
        'b' => 'p',
        'd' => 't',
        _ => return None,
    };
    Some(format!("{}{hard}", &start[..start.len() - 1]))
}

/// Turkish endings without accents, for names that are written without an apostrophe.
static ENDING: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:[yns]?[aeiu]|[nd]?[dt][ae]n?|[yns]?[iu][nm]|y?l[ae]|l[ae]r|l[iu]k?|c[aeiu]|ki|[dt][iu]r|[iu]m[iu]z|gil|s[iu]z){1,4}$",
    )
});

static EMAILS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"[\w.+%'-]*[\w+%-]@[\w-]+(?:\.[\w-]+)+"));
static ELEVEN_DIGITS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[1-9][0-9]{10}"));
static IBANS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"[A-Za-z]{2}[0-9]{2}(?:[ \u{a0}-]?[A-Za-z0-9]){11,30}"));
static TURKISH_PHONES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?:0[ .-]?)?\(?[2-58][0-9]{2}\)?[ .\-/]{0,2}[0-9]{3}[ .-]?[0-9]{2}[ .-]?[0-9]{2}")
});
static FOREIGN_PHONES: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:\+|00)[ ]?[1-9][0-9 ().\-/]{6,20}[0-9]"));

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// Turkish identity numbers, IBANs, phone numbers and e-mail addresses in `text`.
pub fn patterns(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut add = |range: Range<usize>, label: &str| {
        spans.push(Span {
            range,
            label: label.to_owned(),
        });
    };
    for found in EMAILS.find_iter(text) {
        add(found.range(), EMAIL);
    }
    if !text.bytes().any(|byte| byte.is_ascii_digit()) {
        return spans;
    }
    for found in IBANS.find_iter(text) {
        if stands_alone(text, &(found.start()..found.start())) {
            if let Some(length) = iban_length(&text[found.start()..]) {
                add(found.start()..found.start() + length, IBAN);
            }
        }
    }
    for found in ELEVEN_DIGITS.find_iter(text) {
        if stands_alone(text, &found.range()) && is_tckn(found.as_str()) {
            add(found.range(), TCKN);
        }
    }
    for found in FOREIGN_PHONES.find_iter(text) {
        let digits = found.as_str().bytes().filter(u8::is_ascii_digit).count();
        if (8..=17).contains(&digits) && stands_alone(text, &found.range()) {
            add(found.range(), PHONE);
        }
    }
    for found in TURKISH_PHONES.find_iter(text) {
        let number = found.as_str();
        // Ten digits in a row are a phone number when they start like a mobile one.
        let bare = number.len() == 10 && !number.starts_with('5');
        if !bare && stands_alone(text, &found.range()) {
            add(found.range(), PHONE);
        }
    }
    spans
}

/// Whether no letter or digit touches `range`.
fn stands_alone(text: &str, range: &Range<usize>) -> bool {
    let before = text[..range.start].chars().next_back();
    let after = text[range.end..].chars().next();
    let after = after.filter(|_| !range.is_empty());
    ![before, after]
        .into_iter()
        .flatten()
        .any(char::is_alphanumeric)
}

/// The checksum of a Turkish identity number.
fn is_tckn(digits: &str) -> bool {
    let digits: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    let [d1, d2, d3, d4, d5, d6, d7, d8, d9, tenth, eleventh] = digits[..] else {
        return false;
    };
    let odd = d1 + d3 + d5 + d7 + d9;
    let even = d2 + d4 + d6 + d8;
    (odd * 7 + 10 * 9 - even) % 10 == tenth && (odd + even + tenth) % 10 == eleventh
}

/// The longest start of `text` that is an IBAN. A Turkish one with a wrong checksum counts too: 24
/// digits after TR are nothing else, and a mistyped one still tells a lot.
fn iban_length(text: &str) -> Option<usize> {
    let mut signs = String::new();
    let mut longest = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            ' ' | '\u{a0}' | '-' => continue,
            c if c.is_ascii_alphanumeric() => signs.push(c.to_ascii_uppercase()),
            _ => break,
        }
        let ends = !chars.peek().is_some_and(|(_, next)| next.is_alphanumeric());
        let turkish =
            signs.len() == 26 && signs.starts_with("TR") && signs[2..].parse::<u128>().is_ok();
        if ends && (turkish || ((15..=34).contains(&signs.len()) && has_iban_checksum(&signs))) {
            longest = Some(at + c.len_utf8());
        }
        if turkish || signs.len() == 34 {
            break;
        }
    }
    longest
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
pub fn all(finder: &Finder, text: &str) -> Vec<Span> {
    join(finder.find(text), patterns(text))
}

pub fn join(known: Vec<Span>, patterns: Vec<Span>) -> Vec<Span> {
    let mut spans = known;
    spans.extend(patterns);
    spans.sort_by_key(|span| span.range.start);
    let mut joined: Vec<Span> = Vec::new();
    for span in spans {
        match joined.last_mut() {
            Some(last) if span.range.start < last.range.end => {
                if span.range.len() > last.range.len() {
                    last.label = span.label;
                }
                last.range.end = last.range.end.max(span.range.end);
            }
            _ => joined.push(span),
        }
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(values: &[&str]) -> Finder {
        let mut finder = Finder::default();
        for value in values {
            assert!(finder.add(value, "Firma"), "{value}");
        }
        finder
    }

    fn found<'a>(finder: &Finder, text: &'a str) -> Vec<&'a str> {
        let spans = all(finder, text);
        spans.into_iter().map(|span| &text[span.range]).collect()
    }

    #[test]
    fn known_values_are_found_in_other_spellings() {
        let finder = known(&["Ayşe Yılmaz", "Işık Dağıtım A.Ş."]);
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
        assert_eq!(found(&finder, "Kayacık Kayseri Arçelikon"), [""; 0]);
    }

    #[test]
    fn short_values_are_not_searched() {
        let mut finder = Finder::default();
        assert!(!finder.add("Su", "Firma"));
        assert!(!finder.add("1250", "Sayı"));
        assert!(!finder.add("--", "Değer"));
        assert!(finder.add("45000", "Sayı"));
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
    fn an_address_with_a_known_name_goes_as_a_whole() {
        let finder = known(&["Ayşe Yılmaz", "Örnek"]);
        let text = "ayse.yilmaz@ornek.com";
        let spans = all(&finder, text);
        assert_eq!(spans.len(), 1);
        assert_eq!(
            (spans[0].range.clone(), spans[0].label.as_str()),
            (0..text.len(), EMAIL)
        );
    }
}
