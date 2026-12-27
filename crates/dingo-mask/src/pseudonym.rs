//! What a pseudonym looks like, and how to find one in text.

use std::collections::HashSet;
use std::ops::Range;

use crate::fold;

pub const PERSON: &str = "Kişi";
pub const COMPANY: &str = "Firma";
pub const NUMBER: &str = "Sayı";
pub const VALUE: &str = "Değer";
pub const COLUMN: &str = "Sütun";
pub const SHEET: &str = "Sayfa";
pub const TABLE: &str = "Tablo";
pub const NAME: &str = "Ad";
pub const LINK: &str = "Link";
pub const TCKN: &str = "TCKN";
pub const IBAN: &str = "IBAN";
pub const PHONE: &str = "Telefon";
pub const EMAIL: &str = "Eposta";

const BUILT_IN: [&str; 13] = [
    PERSON, COMPANY, NUMBER, VALUE, COLUMN, SHEET, TABLE, NAME, LINK, TCKN, IBAN, PHONE, EMAIL,
];

/// Text with the form of a pseudonym. Whether a vault knows it is another question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub range: Range<usize>,
    /// The label as [`fold::loose`] writes it, and the digits.
    pub name: (String, String),
    /// 1 for the first spelling of the value, 2 for `Label_014v2`.
    pub spelling: usize,
}

/// The pseudonym of a value, `Kişi_014`, and of its second spelling, `Kişi_014v2`.
///
/// The number of the spelling cannot follow a `_`: people and agents name files `Kişi_014_2.xlsx`,
/// and nothing would tell the two apart. No Turkish ending starts with a `v` and a digit, `\w+`
/// takes the pseudonym as one word, and an agent that drops the `v2` still names the right value.
pub fn name(label: &str, digits: &str, spelling: usize) -> String {
    match spelling {
        1 => format!("{label}_{digits}"),
        _ => format!("{label}_{digits}v{spelling}"),
    }
}

/// The number of the spelling at the start of `text`, which stands after the digits of a
/// pseudonym, and how long it is. One that is too large gives 0, which no spelling has.
fn spelling(text: &str) -> (usize, usize) {
    let Some(number) = text.strip_prefix(['v', 'V']) else {
        return (1, 0);
    };
    match number.bytes().take_while(u8::is_ascii_digit).count() {
        0 => (1, 0),
        length => (number[..length].parse().unwrap_or(0), 1 + length),
    }
}

/// Whether a pseudonym before `text` would take in its start.
pub fn goes_on(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit()) || spelling(text).1 > 0
}

/// The labels that make `Label_014` a pseudonym.
#[derive(Debug, Clone)]
pub struct Labels(HashSet<String>);

impl Labels {
    pub fn new<'a>(own: impl Iterator<Item = &'a str>) -> Self {
        Self(BUILT_IN.into_iter().chain(own).map(fold::loose).collect())
    }

    pub fn add(&mut self, label: &str) {
        self.0.insert(fold::loose(label));
    }

    /// Every `Label_014` in `text`. The capitals and accents of the label do not count, because an
    /// agent changes them in headings and file names, nor does the `\` that Markdown puts before
    /// the line. All digits belong to it: `Kişi_01` is not in `Kişi_014`. Another pseudonym can
    /// touch it, but no word: `eskiKişi_014` can be any name.
    pub fn find(&self, text: &str) -> Vec<Found> {
        self.search(text, false)
    }

    /// Every `eskiKişi_014` in `text`, which [`Labels::find`] leaves out. The name is the one of
    /// the pseudonym at its end.
    pub fn find_glued(&self, text: &str) -> Vec<Found> {
        self.search(text, true)
    }

    fn search(&self, text: &str, glued: bool) -> Vec<Found> {
        let mut found = Vec::new();
        let mut last_end = 0;
        for (line, _) in text.match_indices('_') {
            let digits = text[line + 1..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            let before = &text[last_end..line];
            let before = before.strip_suffix('\\').unwrap_or(before);
            let run = last_run(before);
            let (Some(word), 1..) = (fold::words(run).pop(), digits) else {
                continue;
            };
            if word.range.end != run.len() {
                continue;
            }
            let start = last_end + before.len() - run.len() + word.range.start;
            let end = line + 1 + digits;
            let digits = text[line + 1..end].to_owned();
            let (spelling, length) = spelling(&text[end..]);
            let range = start..end + length;
            if self.0.contains(&word.folded) {
                last_end = range.end;
                if !glued {
                    let name = (word.folded, digits);
                    found.push(Found {
                        range,
                        name,
                        spelling,
                    });
                }
            } else if glued {
                let labels = self.0.iter();
                let ends = labels.filter(|label| word.folded.ends_with(label.as_str()));
                found.extend(ends.map(|label| Found {
                    range: range.clone(),
                    name: (label.clone(), digits.clone()),
                    spelling,
                }));
            }
        }
        found
    }
}

/// The end of `text` that can hold a label, so that a long text is not read again for each line.
fn last_run(text: &str) -> &str {
    let from = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| !c.is_whitespace() && *c != '_')
        .last()
        .map_or(text.len(), |(at, _)| at);
    &text[from..]
}

/// Whether `label` can be the first part of a pseudonym.
pub fn is_label(label: &str) -> bool {
    label.chars().all(char::is_alphabetic) && (1..=12).contains(&label.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<&str> {
        let labels = Labels::new(["Sicil"].into_iter());
        let found = labels.find(text);
        found.into_iter().map(|one| &text[one.range]).collect()
    }

    #[test]
    fn finds_whole_pseudonyms_only() {
        assert_eq!(found("Kişi_014'in, Kişi_01."), ["Kişi_014", "Kişi_01"]);
        assert_eq!(found("KİŞİ_014 kisi_014"), ["KİŞİ_014", "kisi_014"]);
        assert_eq!(found("Kis\u{327}i_014"), ["Kis\u{327}i_014"]);
        assert_eq!(found(r"**Firma\_07**ten"), [r"Firma\_07"]);
        assert_eq!(found("rapor_Sicil_003_v2.csv"), ["Sicil_003"]);
        assert_eq!(
            found("Kişi_014v2'ye KİŞİ_014V12ten Kişi_014ve Kişi_014v Kişi_1v2Firma_7"),
            [
                "Kişi_014v2",
                "KİŞİ_014V12",
                "Kişi_014",
                "Kişi_014",
                "Kişi_1v2",
                "Firma_7"
            ]
        );
        assert_eq!(
            found("Kişi_014Firma_07Kişi_1"),
            ["Kişi_014", "Firma_07", "Kişi_1"]
        );
        assert_eq!(
            found("Rapor_2025 EskiKişi_01 2Kişi_01 Kişi_ Kişi 01"),
            [""; 0]
        );
    }
}
