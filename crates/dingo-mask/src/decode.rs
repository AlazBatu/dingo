//! Text as somebody reads it who undoes a wrong or a second encoding: `Karata%C5%9F`,
//! `Karata&#351;`, `KarataÅŸ` and `Karata\\u015f` are all `Karataş`.

use std::sync::LazyLock;

use regex::{Captures, Regex};

static CODES: LazyLock<Regex> = LazyLock::new(|| {
    let codes = r"(?x)
        &\#(?P<decimal>[0-9]{2,7});?
        | &\#[xX](?P<hex>[0-9a-fA-F]{2,6});?
        | &(?P<name>[a-zA-Z]{2,8});
        | \\+u(?P<unit>[0-9a-fA-F]{4})
        | (?P<bytes>(?:%[0-9a-fA-F]{2})+ | (?:=[0-9A-F]{2}){2,} | (?:\\x[0-9a-fA-F]{2})+)
        | (?P<twice>[ÃÄÅ][\u{80}-\u{bf}€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ])";
    Regex::new(codes).expect("the pattern is constant")
});

const NAMES: [(&str, char); 21] = [
    ("amp", '&'),
    ("nbsp", ' '),
    ("quot", '"'),
    ("apos", '\''),
    ("shy", '\u{ad}'),
    ("ccedil", 'ç'),
    ("Ccedil", 'Ç'),
    ("gbreve", 'ğ'),
    ("Gbreve", 'Ğ'),
    ("imath", 'ı'),
    ("inodot", 'ı'),
    ("Idot", 'İ'),
    ("ouml", 'ö'),
    ("Ouml", 'Ö'),
    ("scedil", 'ş'),
    ("Scedil", 'Ş'),
    ("uuml", 'ü'),
    ("Uuml", 'Ü'),
    ("acirc", 'â'),
    ("icirc", 'î'),
    ("ucirc", 'û'),
];

/// What Windows shows for the bytes from 0x80 to 0x9f.
const WINDOWS: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

/// The lines of `text` that have such codes, decoded and with the lines around them, or nothing
/// when there are none.
pub fn decoded(text: &str) -> Option<String> {
    let mut found = String::new();
    let mut end = 0;
    for code in CODES.find_iter(text) {
        if code.start() < end {
            continue;
        }
        let line_before = |at: usize| text[..at].rfind('\n').unwrap_or(0);
        let line_after = |at: usize| {
            text[at..]
                .find('\n')
                .map_or(text.len(), |next| at + next + 1)
        };
        let around = line_before(line_before(code.start()))..line_after(line_after(code.end()));
        end = line_after(code.end());
        let mut part = text[around].to_owned();
        let mut changed = false;
        // A code can be encoded again: `%25C5%259F`.
        for _ in 0..3 {
            let next = CODES.replace_all(&part, |code: &Captures<'_>| decode(code, &part));
            if *next == *part {
                break;
            }
            part = next.into_owned();
            changed = true;
        }
        if changed {
            found.push_str(&part);
            found.push_str("\n\n");
        }
    }
    (!found.is_empty()).then_some(found)
}

fn decode(code: &Captures<'_>, text: &str) -> String {
    let whole = code.get(0).map_or("", |whole| whole.as_str());
    let number = |name: &str, radix: u32| {
        let digits = code.name(name)?;
        char::from_u32(u32::from_str_radix(digits.as_str(), radix).ok()?)
    };
    let named = || {
        let name = code.name("name")?.as_str();
        NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, c)| *c)
    };
    let one = number("decimal", 10)
        .or_else(|| number("hex", 16))
        .or_else(|| number("unit", 16))
        .or_else(named);
    if let Some(c) = one {
        return c.to_string();
    }
    let bytes: Vec<u8> = if let Some(twice) = code.name("twice") {
        twice.as_str().chars().filter_map(windows_byte).collect()
    } else if let Some(codes) = code.name("bytes") {
        let codes = codes.as_str();
        // `%20 artış` is a number, `Elif%20Can` is not.
        let end = code.get(0).map_or(0, |whole| whole.end());
        let before = text[..end - codes.len()].chars().next_back();
        let touches = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let digits = codes
            .split(['%', '=', 'x', '\\'])
            .filter(|digits| !digits.is_empty());
        let bytes: Vec<u8> = digits
            .filter_map(|digits| u8::from_str_radix(digits, 16).ok())
            .collect();
        let is_plain = bytes.iter().all(u8::is_ascii);
        if is_plain && !(touches(before) && touches(text[end..].chars().next())) {
            return whole.to_owned();
        }
        bytes
    } else {
        return whole.to_owned();
    };
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => err.as_bytes().iter().map(|byte| turkish(*byte)).collect(),
    }
}

fn windows_byte(c: char) -> Option<u8> {
    let at = WINDOWS.iter().position(|known| *known == c);
    at.map(|at| 0x80 + at as u8)
        .or_else(|| u8::try_from(u32::from(c)).ok())
}

/// The letter that a byte is in the Turkish code pages.
fn turkish(byte: u8) -> char {
    match byte {
        0xd0 => 'Ğ',
        0xdd => 'İ',
        0xde => 'Ş',
        0xf0 => 'ğ',
        0xfd => 'ı',
        0xfe => 'ş',
        byte => char::from(byte),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_become_the_letters_they_stand_for() {
        for text in [
            "Elif%20Karata%C5%9F",
            "Elif%20Karata%c5%9f",
            "Elif%20Karata%FE",
            "Elif%2520Karata%25C5%259F",
            "Elif Karata&#351;",
            "Elif Karata&#x15F;",
            "Elif&nbsp;Karata&scedil;",
            "Elif Karata&amp;#351;",
            "Elif KarataÅŸ",
            "Elif Karata\u{c5}\u{9f}",
            "Elif Karata\\u015f",
            "Elif Karata=C5=9F",
        ] {
            assert_eq!(decoded(text).unwrap().trim(), "Elif Karataş", "{text}");
        }
        for text in [
            "%20 artış, %50'si ve 100%",
            "A&B; Ar-Ge & Üretim",
            "a=10=20",
            "C:\\users",
            "Ankara ÄB",
        ] {
            assert_eq!(decoded(text), None, "{text}");
        }
    }

    #[test]
    fn only_the_lines_around_a_code_are_read_again() {
        let text = "bir\niki\nüç%C3%BC\ndört\nbeş";
        assert_eq!(decoded(text).unwrap().trim(), "iki\nüçü\ndört");
    }
}
