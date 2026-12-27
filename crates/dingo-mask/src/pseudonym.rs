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
    /// the line. All digits belong to it: `Kişi_01` is not in `Kişi_014`.
    pub fn find(&self, text: &str) -> Vec<Found> {
        let mut found = Vec::new();
        for (line, _) in text.match_indices('_') {
            let digits = text[line + 1..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            let before = &text[..line];
            let before = before.strip_suffix('\\').unwrap_or(before);
            let label = fold::words(last_run(before)).pop();
            let (Some(label), 1..) = (label, digits) else {
                continue;
            };
            let run = before.len() - last_run(before).len();
            if run + label.range.end == before.len() && self.0.contains(&label.folded) {
                found.push(Found {
                    range: run + label.range.start..line + 1 + digits,
                    name: (label.folded, text[line + 1..line + 1 + digits].to_owned()),
                });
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
            found("Rapor_2025 EskiKişi_01 2Kişi_01 Kişi_ Kişi 01"),
            [""; 0]
        );
    }
}
