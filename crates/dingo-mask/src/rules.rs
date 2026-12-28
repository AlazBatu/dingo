//! The rules file: what the columns of which files hold.

use std::collections::BTreeMap;
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;

use crate::number::Style;
use crate::{fold, pseudonym, Error, Result};

/// What a column holds, and so what happens to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rule {
    /// Numbers stay as they are. Text is searched like free text.
    Keep,
    /// Free text: known values and patterns in it are replaced.
    Text,
    /// Numbers are multiplied by the secret factor of the vault.
    Multiply,
    /// Numbers become placeholders.
    Code,
    /// Every cell is one value of this kind.
    Kind(String),
}

/// The rules of a folder.
#[derive(Debug, Default)]
pub struct Rules(Vec<FileRules>);

#[derive(Debug)]
struct FileRules {
    file: GlobMatcher,
    whole_path: bool,
    sheet: Option<(String, GlobMatcher)>,
    header_row: Option<u32>,
    style: Option<Style>,
    delimiter: Option<char>,
    other_text: bool,
    columns: BTreeMap<String, Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRules {
    #[serde(default)]
    file: Vec<RawFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    r#match: String,
    sheet: Option<String>,
    header_row: Option<u32>,
    decimal: Option<String>,
    delimiter: Option<char>,
    other_text: Option<OtherText>,
    #[serde(default)]
    columns: BTreeMap<String, toml::Value>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum OtherText {
    Text,
    Hide,
}

impl Rules {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|err| Error::Rules(err.to_string()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawRules = toml::from_str(text).map_err(|err| {
            let before = &text[..err.span().map_or(0, |span| span.start)];
            let line = before.matches('\n').count() + 1;
            Error::Rules(format!("line {line}: {}", err.message()))
        })?;
        raw.file
            .into_iter()
            .map(FileRules::parse)
            .collect::<Result<_>>()
            .map(Self)
    }

    /// The labels that columns of these rules give to their pseudonyms.
    pub(crate) fn labels(&self) -> impl Iterator<Item = &str> {
        let columns = self.0.iter().flat_map(|rules| rules.columns.values());
        columns.filter_map(|rule| match rule {
            Rule::Kind(label) => Some(label.as_str()),
            _ => None,
        })
    }

    /// The rules for one table: a csv file, or one sheet of a workbook. `path` is the real path
    /// inside the folder, with `/` between its parts.
    pub(crate) fn table(&self, path: &str, sheet: Option<&str>) -> Table<'_> {
        let fits = |rules: &&FileRules| {
            let name = path.rsplit('/').next().unwrap_or(path);
            let sheet_fits = match (&rules.sheet, sheet) {
                (None, _) => true,
                (Some((_, glob)), Some(sheet)) => glob.is_match(name_key(sheet)),
                (Some(_), None) => false,
            };
            let path = if rules.whole_path { path } else { name };
            sheet_fits && rules.file.is_match(name_key(path))
        };
        Table(self.0.iter().filter(fits).collect())
    }
}

/// The rules that fit one table. Where several name the same thing, the first one counts.
#[derive(Debug, Clone)]
pub(crate) struct Table<'a>(Vec<&'a FileRules>);

impl<'a> Table<'a> {
    pub fn rule(&self, header: &str) -> Option<&'a Rule> {
        let key = header_key(header);
        self.0.iter().find_map(|rules| rules.columns.get(&key))
    }

    /// The row with the names of the columns, counted from 1.
    pub fn header_row(&self) -> u32 {
        self.0
            .iter()
            .find_map(|rules| rules.header_row)
            .unwrap_or(1)
    }

    pub fn style(&self) -> Style {
        self.0
            .iter()
            .find_map(|rules| rules.style)
            .unwrap_or(Style::Dot)
    }

    pub fn delimiter(&self) -> Option<char> {
        self.0.iter().find_map(|rules| rules.delimiter)
    }

    /// Whether comments, titles and other text outside the cells are free text. Without this they
    /// are hidden as a whole.
    pub fn other_text(&self) -> bool {
        self.0.iter().any(|rules| rules.other_text)
    }

    /// Whether the user wrote exactly this name of a sheet.
    pub fn names_sheet(&self, sheet: &str) -> bool {
        let key = name_key(sheet);
        let named = |rules: &&FileRules| rules.sheet.as_ref().is_some_and(|(name, _)| *name == key);
        self.0.iter().any(named)
    }
}

pub(crate) fn header_key(header: &str) -> String {
    let words: Vec<_> = header.split_whitespace().collect();
    name_key(&words.join(" "))
}

/// Names of columns, sheets and files, unlike values, are also the same when only their kind of i
/// differs: `ID` and `id`.
fn name_key(name: &str) -> String {
    fold::same_value_key(name).replace('ı', "i")
}

impl FileRules {
    fn parse(raw: RawFile) -> Result<Self> {
        let mut columns = BTreeMap::new();
        for (name, rule) in raw.columns {
            let rule = parse_rule(&rule)
                .ok_or_else(|| Error::Rules(format!("column \"{name}\" needs {CHOICES}")))?;
            if columns.insert(header_key(&name), rule).is_some() {
                return Err(Error::Rules(format!("column \"{name}\" is there twice")));
            }
        }
        let style = match raw.decimal.as_deref() {
            None => None,
            Some(".") => Some(Style::Dot),
            Some(",") => Some(Style::Comma),
            Some(_) => return Err(Error::Rules("decimal is \".\" or \",\"".to_owned())),
        };
        if raw.header_row == Some(0) {
            return Err(Error::Rules("header_row counts from 1".to_owned()));
        }
        if raw
            .delimiter
            .is_some_and(|c| !c.is_ascii() || matches!(c, '"' | '\n' | '\r'))
        {
            return Err(Error::Rules("this delimiter cannot be used".to_owned()));
        }
        let sheet = raw.sheet.map(|name| name_key(&name));
        let sheet = sheet.map(|name| glob(&name).map(|glob| (name, glob)));
        Ok(Self {
            whole_path: raw.r#match.contains('/'),
            file: glob(&name_key(&raw.r#match))?,
            sheet: sheet.transpose()?,
            header_row: raw.header_row,
            style,
            delimiter: raw.delimiter,
            other_text: raw.other_text == Some(OtherText::Text),
            columns,
        })
    }
}

fn glob(pattern: &str) -> Result<GlobMatcher> {
    let glob = GlobBuilder::new(pattern).literal_separator(true).build();
    glob.map(|glob| glob.compile_matcher())
        .map_err(|err| Error::Rules(format!("a pattern does not work: {}", err.kind())))
}

const CHOICES: &str = "one of \"person\", \"company\", \"text\", \"keep\", \"multiply\", \"code\" \
                       or { kind = \"Label\" } with up to 12 letters";

fn parse_rule(rule: &toml::Value) -> Option<Rule> {
    if let Some(table) = rule.as_table() {
        let label = table.get("kind")?.as_str()?;
        return (table.len() == 1 && pseudonym::is_label(label))
            .then(|| Rule::Kind(label.to_owned()));
    }
    Some(match rule.as_str()? {
        "person" => Rule::Kind(pseudonym::PERSON.to_owned()),
        "company" => Rule::Kind(pseudonym::COMPANY.to_owned()),
        "text" => Rule::Text,
        "keep" => Rule::Keep,
        "multiply" => Rule::Multiply,
        "code" => Rule::Code,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_rule_that_names_a_column_counts() {
        let rules = Rules::parse(
            r#"
            [[file]]
            match = "satış*.xlsx"
            sheet = "Ocak"
            header_row = 4
            [file.columns]
            "Müşteri" = "company"
            [[file]]
            match = "*"
            [file.columns]
            "müşteri" = "keep"
            "Sicil  No" = { kind = "Sicil" }
            [[file]]
            match = "arşiv/*.csv"
            decimal = ","
            "#,
        )
        .unwrap();
        let table = rules.table("alt/SATIŞ 2025.xlsx", Some("OCAK"));
        assert_eq!(table.rule(" MÜŞTERİ"), Some(&Rule::Kind("Firma".into())));
        assert_eq!(table.rule("Sicil\nNo"), Some(&Rule::Kind("Sicil".into())));
        assert_eq!(table.rule("Tutar"), None);
        assert_eq!(table.header_row(), 4);
        assert!(table.names_sheet("Ocak") && !table.names_sheet("Şubat"));
        let table = rules.table("satış.csv", None);
        assert_eq!(table.rule("Müşteri"), Some(&Rule::Keep));
        assert_eq!(rules.table("arşiv/a.csv", None).style(), Style::Comma);
        assert_eq!(rules.table("a.csv", None).style(), Style::Dot);
    }

    #[test]
    fn a_mistake_is_an_error_and_not_a_missing_rule() {
        for (text, part) in [
            ("[[file]]\nmatch = \"*\"\ncolumn = 1", "line 3"),
            (
                "[[file]]\nmatch = \"*\"\ncolumns = { A = \"kep\" }",
                "column \"A\"",
            ),
            (
                "[[file]]\nmatch = \"*\"\ncolumns = { A = { kind = \"a_1\" } }",
                "column \"A\"",
            ),
            (
                "[[file]]\nmatch = \"*\"\ncolumns = { A = \"keep\", a = \"text\" }",
                "twice",
            ),
            ("[[file]]\nmatch = \"[\"", "pattern"),
            ("[[file]]\nmatch = \"*\"\ndecimal = \";\"", "decimal"),
            ("[[file]]\nmatch = \"*\"\nheader_row = 0", "header_row"),
        ] {
            let err = Rules::parse(text).unwrap_err().to_string();
            assert!(err.contains(part), "{err}");
        }
    }
}
