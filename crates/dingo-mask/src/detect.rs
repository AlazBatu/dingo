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
fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// Turkish identity numbers, IBANs, phone numbers and e-mail addresses in `text`. Each place where
/// one can start is tried by itself, so that a wrong guess never hides the number after it. The
/// results can overlap.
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
    let bytes = text.as_bytes();
    let is_digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    for at in (0..bytes.len()).filter(|at| is_digit(*at)) {
        let letters = at.checked_sub(2).and_then(|start| text.get(start..at));
        if let Some(country) = letters.filter(|country| country.is_ascii()) {
            if let Some(length) = iban_length(country, &text[at - 2..]) {
                add(at - 2..at - 2 + length, IBAN);
            }
        }
        if at > 0 && is_digit(at - 1) {
            continue;
        }
        let run = text[at..].bytes().take_while(u8::is_ascii_digit).count();
        if is_tckn(&text[at..at + run]) {
            add(at..at + run, TCKN);
        }
        if let Some(range) = phone(text, at) {
            add(range, PHONE);
        }
    }
    spans
}

struct Digit {
    value: u8,
    end: usize,
    /// Whether something stands between it and the digit before.
    apart: bool,
}

/// The phone number whose first digit is at `at`.
fn phone(text: &str, at: usize) -> Option<Range<usize>> {
    let mut digits: Vec<Digit> = Vec::new();
    let mut gap = 0;
    for (index, c) in text[at..].char_indices() {
        if c.is_ascii_digit() {
            digits.push(Digit {
                value: c as u8,
                end: at + index + 1,
                apart: gap > 0,
            });
            gap = 0;
        } else if " \u{a0}\u{202f}\t().-/".contains(c) && gap < 3 && digits.len() < 20 {
            gap += 1;
        } else {
            break;
        }
    }
    let before = text[..at].strip_suffix(' ').unwrap_or(&text[..at]);
    let has_plus = before.ends_with('+');
    let length = turkish_length(&digits).or_else(|| foreign_length(&digits, has_plus))?;
    let end = digits[length - 1].end;
    let mut start = if has_plus { before.len() - 1 } else { at };
    if text[..start].ends_with('(') && text[start..end].contains(')') {
        start -= 1;
    }
    Some(start..end)
}

/// Ten digits after `0`, `90` or both, or alone in the usual groups.
fn turkish_length(digits: &[Digit]) -> Option<usize> {
    let values: Vec<u8> = digits.iter().map(|digit| digit.value).collect();
    ["00900", "0090", "900", "90", "0", ""]
        .iter()
        .find_map(|prefix| {
            let number = digits.get(prefix.len()..prefix.len() + 10)?;
            let next = digits.get(prefix.len() + 10);
            let area = matches!(number[0].value, b'2'..=b'5' | b'8') && !number[1].apart;
            let fits = values.starts_with(prefix.as_bytes())
                && area
                && !number[2].apart
                && next.is_none_or(|next| next.apart);
            let gaps = |at: &usize| number[*at].apart;
            let is_usual = (1..10).filter(gaps).all(|at| matches!(at, 3 | 6 | 8))
                && ((1..10).any(|at| gaps(&at)) || number[0].value == b'5');
            (fits && (!prefix.is_empty() || is_usual)).then_some(prefix.len() + 10)
        })
}

/// 8 to 15 digits after `+` or `00`, up to the end of a group.
fn foreign_length(digits: &[Digit], has_plus: bool) -> Option<usize> {
    let zeros = digits
        .iter()
        .take_while(|digit| digit.value == b'0')
        .count();
    let prefix = match (has_plus, zeros) {
        (true, 0) => 0,
        (false, 2) => 2,
        _ => return None,
    };
    let is_end = |length: &usize| digits.get(*length).is_none_or(|next| next.apart);
    let most = digits.len().min(prefix + 15);
    (prefix + 8..=most).rev().find(is_end)
}

/// The checksum of a Turkish identity number.
fn is_tckn(digits: &str) -> bool {
    let digits: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    let [d1, d2, d3, d4, d5, d6, d7, d8, d9, tenth, eleventh] = digits[..] else {
        return false;
    };
    if d1 == 0 {
        return false;
    }
    let odd = d1 + d3 + d5 + d7 + d9;
    let even = d2 + d4 + d6 + d8;
    (odd * 7 + 10 * 9 - even) % 10 == tenth && (odd + even + tenth) % 10 == eleventh
}

/// How many signs the IBANs of each country have.
const IBAN_LENGTHS: &str = "AD24 AE23 AL28 AT20 AZ28 BA20 BE16 BG22 BH22 BI27 BR29 BY28 CH21 CR22 \
    CY28 CZ24 DE22 DJ27 DK18 DO28 EE20 EG29 ES24 FI18 FK18 FO18 FR27 GB22 GE22 GI23 GL18 GR27 GT28 \
    HN28 HR21 HU28 IE22 IL23 IQ23 IS26 IT27 JO30 KW30 KZ20 LB28 LC32 LI21 LT20 LU20 LV21 LY25 MC27 \
    MD24 ME22 MK19 MN20 MR27 MT31 MU30 NI28 NL18 NO15 OM23 PK24 PL28 PS29 PT25 QA29 RO24 RS22 RU33 \
    SA24 SC31 SD18 SE24 SI19 SK24 SM27 SO23 ST25 SV28 TL23 TN24 TR26 UA29 VA22 VG24 XK20 YE30";

/// The length of the IBAN at the start of `text`, which begins with `country`. Any signs can stand
/// between its groups, also the end of a line. A Turkish one with a wrong checksum counts too: 24
/// digits after TR are nothing else, and a mistyped one still tells a lot.
fn iban_length(country: &str, text: &str) -> Option<usize> {
    let country = country.to_ascii_uppercase();
    let mut lengths = IBAN_LENGTHS.split_whitespace();
    let length: usize = lengths.find_map(|entry| entry.strip_prefix(&country)?.parse().ok())?;
    let mut signs = String::new();
    let mut gap = 0;
    for (at, c) in text.char_indices() {
        if !c.is_ascii_alphanumeric() {
            gap += 1;
            if gap > 3 || c.is_alphanumeric() {
                return None;
            }
            continue;
        }
        gap = 0;
        signs.push(c.to_ascii_uppercase());
        if signs.len() == length {
            let next = text[at + 1..].bytes().next();
            let ends = !next.is_some_and(|next| next.is_ascii_digit());
            let turkish = country == "TR" && signs[2..].bytes().all(|sign| sign.is_ascii_digit());
            return (ends && (turkish || has_iban_checksum(&signs))).then_some(at + 1);
        }
    }
    None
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

/// Grows each span over the letters and digits that touch it, so that its pseudonym stands alone:
/// in `TelTelefon_162` or `Firma_0075` nobody finds it again.
pub fn stand_alone(text: &str, mut spans: Vec<Span>) -> Vec<Span> {
    for Span { range, .. } in &mut spans {
        let before = text[..range.start].trim_end_matches(fold::in_word);
        range.start = before.len();
        let after = &text[range.end..];
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            range.end = text.len() - after.trim_start_matches(fold::in_word).len();
        }
    }
    join(spans, Vec::new())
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
    fn no_pattern_hides_the_next_one() {
        const TR: &str = "TR33 0006 1005 1978 6457 8413 26";
        const DE: &str = "DE89 3704 0044 0532 0130 00";
        let none = Finder::default();
        let glued = TR.replace(' ', "");
        for (text, values) in [
            (format!("Fatura2025 {TR}"), vec![TR]),
            (format!("ab20 {TR}"), vec![TR]),
            (format!("DE2025 {glued}"), vec![&*glued]),
            (format!("{TR} {TR}"), vec![TR, TR]),
            (format!("{DE} {TR} {DE}"), vec![DE, TR, DE]),
            (format!("{glued} / {glued}"), vec![&*glued, &*glued]),
            (format!("IBAN{glued}ya"), vec![&*glued]),
            (
                "TR33 0006 1005 1978\r\n6457 8413 26".to_owned(),
                vec!["TR33 0006 1005 1978\r\n6457 8413 26"],
            ),
            ("905321234567".to_owned(), vec!["905321234567"]),
            ("90 532 123 45 67".to_owned(), vec!["90 532 123 45 67"]),
            ("902121234567 no".to_owned(), vec!["902121234567"]),
            ("0532 1234 567".to_owned(), vec!["0532 1234 567"]),
            ("tel05321234567".to_owned(), vec!["05321234567"]),
            ("(532) 123 45 67".to_owned(), vec!["(532) 123 45 67"]),
            (
                "0532 123 45 67 0533 123 45 67".to_owned(),
                vec!["0532 123 45 67", "0533 123 45 67"],
            ),
            ("TC10000000146".to_owned(), vec!["10000000146"]),
            ("10000000146 10000000146".to_owned(), vec!["10000000146"; 2]),
        ] {
            assert_eq!(found(&none, &text), values, "{text}");
        }
        // Where one number ends and the next starts is not always clear, but no digit stays.
        for text in [
            "+90 532 123 45 67 0533 123 45 67",
            // The end of the first and the start of the second look like a phone number too.
            "GB05-7142-1702-5858-0856-25 90406 0363805",
            "+49 30 901820 +90 532 123 45 67",
            "00905321234567 905321234567",
        ] {
            let mut left = text.to_owned();
            for span in all(&none, text).iter().rev() {
                left.replace_range(span.range.clone(), "");
            }
            assert!(
                !left.contains(|c: char| c.is_ascii_digit()),
                "{text}: {left}"
            );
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
