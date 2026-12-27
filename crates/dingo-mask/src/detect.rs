//! Finds real values in free text: first those that the vault knows, then patterns.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::apart::{self, Touch};
use crate::fold;
use crate::pseudonym::{self, EMAIL, IBAN, PHONE, TCKN};

/// A part of a text that must not stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub label: String,
    /// The place in the vault of the value that it is a spelling of.
    pub known: Option<u32>,
}

struct Known {
    label: String,
    /// The place in the vault, unless it is a number: 450.00 and 45.000 have the same digits.
    at: Option<u32>,
    key: String,
    /// What stands before the first letter and after the last, such as the last point of `A.Ş.`
    before: String,
    after: String,
    long: bool,
    number: bool,
    /// The last letter is the soft one that it has before a vowel: `Arçeliğ` in `Arçeliği`.
    soft: bool,
}

/// The values that start with the same letters.
#[derive(Default)]
struct Node {
    next: Vec<(char, u32)>,
    known: Vec<Known>,
}

/// The values of a vault as a tree of their letters, ready for a search that forgives capitals,
/// accents, signs and Turkish endings.
pub struct Finder(Vec<Node>);

impl Default for Finder {
    fn default() -> Self {
        Self(vec![Node::default()])
    }
}

impl Finder {
    /// Whether the value can be searched for. A short one would be found everywhere.
    pub fn add(&mut self, value: &str, label: &str, at: u32) -> bool {
        let words = fold::words(value);
        let letters: String = words.iter().map(|word| word.folded.as_str()).collect();
        let (Some(first), Some(last)) = (words.first(), words.last()) else {
            return false;
        };
        let number = apart::is_number(&letters);
        if letters.chars().count() < if number { 5 } else { 3 } {
            return false;
        }
        let mut add = |letters: &str, soft: bool| {
            let known = Known {
                label: label.to_owned(),
                at: (!number).then_some(at),
                key: fold::identity_key(value),
                before: value[..first.range.start].to_owned(),
                after: value[last.range.end..].to_owned(),
                long: apart::is_long(letters),
                number,
                soft,
            };
            self.node(letters).known.push(known);
        };
        add(&letters, false);
        if let Some(letters) = soften(&letters) {
            add(&letters, true);
        }
        true
    }

    fn node(&mut self, letters: &str) -> &mut Node {
        let mut at = 0;
        for letter in letters.chars() {
            at = self.child(at, letter).unwrap_or_else(|| {
                let new = self.0.len();
                self.0.push(Node::default());
                self.0[at].next.push((letter, new as u32));
                new
            });
        }
        &mut self.0[at]
    }

    fn child(&self, at: usize, letter: char) -> Option<usize> {
        let mut next = self.0[at].next.iter();
        next.find(|(other, _)| *other == letter)
            .map(|(_, at)| *at as usize)
    }

    /// Parts of `text` that are a known value, in order and without overlap. A part takes in the
    /// letters that touch the value, but not a Turkish ending.
    pub fn find(&self, text: &str) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        let mut end = 0;
        // What touches a value is only added when all are found: in `AliAyşe Yılmaz` it is a name.
        let mut touching = Vec::new();
        for (at, c) in text.char_indices() {
            if at < end || !c.is_alphanumeric() {
                continue;
            }
            let is_apart = || apart::touch(text, at) == Touch::Apart;
            if let Some((span, more)) = self.starting(text, at, &is_apart) {
                end = span.range.end;
                touching.push(more);
                spans.push(span);
            }
        }
        for at in 0..spans.len() {
            let next = spans
                .get(at + 1)
                .map_or(text.len(), |next| next.range.start);
            let end = spans[at].range.end;
            spans[at].range.end = (end + touching[at]).min(next.max(end));
        }
        join(spans, Vec::new())
    }

    /// The longest value whose first letter is at `start`, and how much after it belongs to it.
    fn starting(
        &self,
        text: &str,
        start: usize,
        is_apart: &dyn Fn() -> bool,
    ) -> Option<(Span, usize)> {
        let mut found: Option<(Span, usize)> = None;
        let mut node = 0;
        let mut last_end = start;
        let mut one_number = true;
        for (at, c) in text[start..].char_indices() {
            if !c.is_alphanumeric() {
                continue;
            }
            let at = start + at;
            for letter in fold::plain(c) {
                let Some(next) = self.child(node, letter) else {
                    return found;
                };
                node = next;
            }
            one_number &= at == last_end || apart::joins_digits(&text[last_end..at]);
            last_end = at + c.len_utf8();
            let mut same_letters = false;
            for known in &self.0[node].known {
                if known.number && !known.long && !one_number {
                    continue;
                }
                let Some((end, more)) = self.end(known, text, start, last_end, is_apart) else {
                    continue;
                };
                if found.as_ref().is_none_or(|(span, _)| span.range.end <= end) {
                    let before = text[..start].ends_with(&known.before);
                    let before = if before { known.before.len() } else { 0 };
                    let span = Span {
                        range: start - before..end,
                        label: known.label.clone(),
                        known: known.at,
                    };
                    // `Can Er` and `Caner` have the same letters.
                    let is_spelled = || fold::identity_key(&text[span.range.clone()]) == known.key;
                    if same_letters && !is_spelled() {
                        continue;
                    }
                    same_letters = true;
                    found = Some((span, more));
                }
            }
        }
        found
    }

    /// Where the value ends if the letters from `start` to `end`, which are all of `known`, are the
    /// value there. The second number is as in [`Finder::starting`].
    fn end(
        &self,
        known: &Known,
        text: &str,
        start: usize,
        end: usize,
        is_apart: &dyn Fn() -> bool,
    ) -> Option<(usize, usize)> {
        let end = end + run(&text[end..], fold::is_silent);
        let rest = &text[end..][..run(&text[end..], fold::in_word)];
        if known.soft && !fold::loose(rest).starts_with(['a', 'e', 'i', 'o', 'u']) {
            return None;
        }
        let touch = apart::touch(text, end);
        let ends = touch == Touch::Apart;
        let has_ending = || {
            // `TelAliDan`: a capital starts a word of its own.
            !(ends && rest.starts_with(char::is_uppercase))
                && ENDING.is_match(&fold::loose(rest))
                // What looks like an ending can be the next name.
                && self.starting(text, end, &|| true).is_none()
        };
        let starts_with_capital = text[start..].starts_with(char::is_uppercase);
        let counts = known.long
            || is_apart()
                && !(known.number && touch == Touch::Number)
                && (ends && !known.soft || starts_with_capital && has_ending());
        if !counts {
            return None;
        }
        if rest.is_empty() {
            let after = text[end..].starts_with(&known.after);
            return Some((end + if after { known.after.len() } else { 0 }, 0));
        }
        Some((end, if has_ending() { 0 } else { rest.len() }))
    }
}

/// How many bytes at the start of `text` fit.
fn run(text: &str, fits: impl Fn(char) -> bool) -> usize {
    text.len() - text.trim_start_matches(fits).len()
}

/// `arcelik` as it is written before a vowel: `arcelig`.
fn soften(letters: &str) -> Option<String> {
    let soft = match letters.chars().last()? {
        'k' => 'g',
        'p' => 'b',
        't' => 'd',
        _ => return None,
    };
    Some(format!("{}{soft}", &letters[..letters.len() - 1]))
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
            known: None,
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
/// in `TelTelefon_162` or `Firma_0075` nobody finds it again. Only another pseudonym can touch it.
pub fn stand_alone(text: &str, spans: Vec<Span>) -> Vec<Span> {
    let mut grown: Vec<Span> = Vec::new();
    let mut spans = join(spans, Vec::new()).into_iter().peekable();
    while let Some(mut span) = spans.next() {
        let last_end = grown.last().map_or(0, |last| last.range.end);
        if span.range.end <= last_end {
            merge(&mut grown, span);
            continue;
        }
        let from = last_end.min(span.range.start);
        let before = text[from..span.range.start].trim_end_matches(fold::in_word);
        span.range.start = from + before.len();
        let after = &text[span.range.end..];
        let is_next = spans
            .peek()
            .is_some_and(|next| next.range.start == span.range.end);
        if pseudonym::goes_on(after) && !is_next {
            span.range.end = text.len() - after.trim_start_matches(fold::in_word).len();
        }
        merge(&mut grown, span);
    }
    grown
}

pub fn join(known: Vec<Span>, patterns: Vec<Span>) -> Vec<Span> {
    let mut spans = known;
    spans.extend(patterns);
    spans.sort_by_key(|span| span.range.start);
    let mut joined: Vec<Span> = Vec::new();
    for span in spans {
        merge(&mut joined, span);
    }
    joined
}

/// Adds a span that does not start before the last one. Where they share text, the longer one says
/// what it is, but two known values in one place are neither of them.
fn merge(spans: &mut Vec<Span>, span: Span) {
    let shares = |last: &&mut Span| span.range.start < last.range.end;
    let Some(last) = spans.last_mut().filter(shares) else {
        return spans.push(span);
    };
    let two = span.known.is_some() && last.known.is_some() && span.known != last.known;
    if span.range.len() > last.range.len() {
        last.label = span.label;
        last.known = span.known;
    }
    if two {
        last.known = None;
    }
    last.range.end = last.range.end.max(span.range.end);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(values: &[&str]) -> Finder {
        let mut finder = Finder::default();
        for value in values {
            assert!(finder.add(value, "Firma", 0), "{value}");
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
        assert_eq!(found(&finder, "Kayacık Kayseri kayalardan"), [""; 0]);
        // It has six letters or more, so whatever touches it is hidden with it.
        assert_eq!(
            found(&finder, "Arçelikon Telarçelikten"),
            ["Arçelikon", "arçelik"]
        );
    }

    #[test]
    fn short_values_are_not_searched() {
        let mut finder = Finder::default();
        assert!(!finder.add("Su", "Firma", 0));
        assert!(!finder.add("1250", "Sayı", 1));
        assert!(!finder.add("--", "Değer", 2));
        assert!(finder.add("45000", "Sayı", 3));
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
