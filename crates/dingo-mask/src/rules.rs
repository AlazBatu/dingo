//! The rules file: what the columns of which files hold.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use serde::de::Error as _;
use serde::ser::SerializeMap as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::number::Style;
use crate::{files, fold, pseudonym, Error, Result};

/// What the user says that a column holds, as `dingo-mask.toml` writes it. With any of these the
/// agent sees the heading of the column. A column without an answer is hidden with its heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holds {
    /// `"person"`: every cell is the name of a person.
    Person,
    /// `"company"`: every cell is the name of a company.
    Company,
    /// `{ kind = "Sicil" }`: every cell is one other value. The label has up to 12 letters.
    Kind(String),
    /// `"text"`: only known names and patterns are replaced.
    Text,
    /// `"keep"`: numbers stay as they are, and text is searched like `Text`.
    Keep,
    /// `"multiply"`: numbers times one secret factor.
    Multiply,
    /// `"code"`: every cell is hidden.
    Code,
}

impl Holds {
    /// `None` when the label of a kind cannot be used.
    fn rule(&self) -> Option<Rule> {
        Some(match self {
            Self::Person => Rule::Kind(pseudonym::PERSON.to_owned()),
            Self::Company => Rule::Kind(pseudonym::COMPANY.to_owned()),
            Self::Kind(label) if pseudonym::is_label(label) => Rule::Kind(label.clone()),
            Self::Kind(_) => return None,
            Self::Text => Rule::Text,
            Self::Keep => Rule::Keep,
            Self::Multiply => Rule::Multiply,
            Self::Code => Rule::Code,
        })
    }

    fn of(rule: &Rule) -> Self {
        match rule {
            Rule::Kind(label) if label == pseudonym::PERSON => Self::Person,
            Rule::Kind(label) if label == pseudonym::COMPANY => Self::Company,
            Rule::Kind(label) => Self::Kind(label.clone()),
            Rule::Text => Self::Text,
            Rule::Keep => Self::Keep,
            Rule::Multiply => Self::Multiply,
            Rule::Code => Self::Code,
        }
    }

    /// Whether the rules can have it, which only depends on the label of a kind.
    pub(crate) fn is_usable(&self) -> bool {
        self.rule().is_some()
    }

    fn parse(value: &toml::Value) -> Option<Self> {
        let holds = if let Some(table) = value.as_table() {
            let label = table.get("kind")?.as_str()?;
            (table.len() == 1).then(|| Self::Kind(label.to_owned()))?
        } else {
            match value.as_str()? {
                "person" => Self::Person,
                "company" => Self::Company,
                "text" => Self::Text,
                "keep" => Self::Keep,
                "multiply" => Self::Multiply,
                "code" => Self::Code,
                _ => return None,
            }
        };
        holds.is_usable().then_some(holds)
    }
}

impl Serialize for Holds {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let word = match self {
            Self::Person => "person",
            Self::Company => "company",
            Self::Text => "text",
            Self::Keep => "keep",
            Self::Multiply => "multiply",
            Self::Code => "code",
            Self::Kind(label) => {
                let mut table = serializer.serialize_map(Some(1))?;
                table.serialize_entry("kind", label)?;
                return table.end();
            }
        };
        serializer.serialize_str(word)
    }
}

impl<'de> Deserialize<'de> for Holds {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = toml::Value::deserialize(deserializer)?;
        Self::parse(&value).ok_or_else(|| D::Error::custom(format!("{NEEDS} {CHOICES}")))
    }
}

/// One table in a folder: a csv file, or one sheet of a workbook. Its `Debug` output has no name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Place {
    /// The real path inside the folder, with `/` between its parts.
    pub file: String,
    pub sheet: Option<String>,
}

impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Place").finish_non_exhaustive()
    }
}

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

/// The rules of a folder. Its `Debug` output has no name of a column, a sheet or a file.
#[derive(Default, Clone)]
pub struct Rules(Vec<FileRules>);

impl fmt::Debug for Rules {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rules")
            .field("files", &self.0.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct FileRules {
    /// As the file has it, to write it again.
    raw: RawFile,
    file: GlobMatcher,
    whole_path: bool,
    sheet: Option<(String, GlobMatcher)>,
    style: Option<Style>,
    columns: BTreeMap<String, Rule>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRules {
    #[serde(default)]
    file: Vec<RawFile>,
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    r#match: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sheet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    header_row: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decimal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delimiter: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_text: Option<OtherText>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    columns: BTreeMap<String, Holds>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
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
            Error::Rules(format!("line {line}: {}", without_names(err.message())))
        })?;
        Self::of(raw.file)
    }

    fn of(raw: Vec<RawFile>) -> Result<Self> {
        let files = raw.into_iter().zip(1..);
        let files = files.map(|(raw, number)| FileRules::parse(raw, number));
        files.collect::<Result<_>>().map(Self)
    }

    /// The text of a `dingo-mask.toml` with these rules. Comments of a file that they were read
    /// from are not in it.
    pub fn to_toml(&self) -> Result<String> {
        let file = self.0.iter().map(|rules| rules.raw.clone()).collect();
        let text = toml::to_string(&RawRules { file });
        // The error would repeat a name.
        let text = text.map_err(|_| Error::Rules("they cannot be written".to_owned()))?;
        Ok(format!("{ABOUT}{text}"))
    }

    /// Writes [`Rules::to_toml`] to `path` in one step, readable for this user only.
    pub fn write(&self, path: &Path) -> Result<()> {
        files::replace(path, self.to_toml()?.as_bytes())
    }

    /// Says in which row of a table the names of its columns are, counted from 1.
    pub fn set_header_row(&mut self, place: &Place, row: u32) -> Result<()> {
        let mut raw = self.raw();
        section(&mut raw, place).header_row = Some(row);
        *self = Self::of(raw)?;
        Ok(())
    }

    fn raw(&self) -> Vec<RawFile> {
        self.0.iter().map(|rules| rules.raw.clone()).collect()
    }

    /// These rules with `changes`, which win over what was there.
    pub(crate) fn with(&self, changes: &Changes<'_>) -> Result<Self> {
        let mut raw = self.raw();
        let everywhere = changes.everywhere.iter();
        let everywhere: BTreeSet<_> = everywhere.map(|(name, _)| header_key(name)).collect();
        raw.retain_mut(|file| {
            let before = file.columns.len();
            file.columns
                .retain(|name, _| !everywhere.contains(&header_key(name)));
            file.columns.len() == before || !file.says_nothing()
        });
        if !changes.everywhere.is_empty() {
            let all = |file: &RawFile| file.r#match == "*" && file.sheet.is_none();
            let at = raw.iter().position(all).unwrap_or_else(|| {
                raw.push(RawFile {
                    r#match: "*".to_owned(),
                    ..RawFile::default()
                });
                raw.len() - 1
            });
            let new = changes.everywhere.iter().cloned();
            raw[at].columns.extend(new);
        }
        for (place, name, holds) in &changes.here {
            let columns = &mut section(&mut raw, place).columns;
            let key = header_key(name);
            columns.retain(|name, _| header_key(name) != key);
            columns.insert(name.clone(), holds.clone());
        }
        for (place, row) in &changes.header_rows {
            section(&mut raw, place).header_row = Some(*row);
        }
        for place in &changes.with_comma {
            section(&mut raw, place).decimal = Some(",".to_owned());
        }
        Self::of(raw)
    }

    /// What these rules say about a column of `place`.
    pub(crate) fn holds(&self, place: &Place, column: &str) -> Option<Holds> {
        self.at(place).rule(column).map(Holds::of)
    }

    pub(crate) fn at(&self, place: &Place) -> Table<'_> {
        self.table(&place.file, place.sheet.as_deref())
    }

    /// The names of columns and sheets that the rules show to the agent.
    pub(crate) fn shown(&self) -> impl Iterator<Item = &str> {
        let columns = self.0.iter().flat_map(|rules| rules.raw.columns.keys());
        let sheets = self.0.iter().filter_map(|rules| rules.raw.sheet.as_ref());
        columns.chain(sheets).map(String::as_str)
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

/// What the answers of the user change.
#[derive(Default)]
pub(crate) struct Changes<'a> {
    /// Columns that hold the same in all tables, also in those that come later.
    pub everywhere: Vec<(String, Holds)>,
    /// Columns of one table. They count before the others.
    pub here: Vec<(&'a Place, String, Holds)>,
    pub header_rows: Vec<(&'a Place, u32)>,
    /// Csv files that write their numbers as `1.234,50`.
    pub with_comma: Vec<&'a Place>,
}

/// The rules for `place` and nothing else, before all others.
fn section<'a>(raw: &'a mut Vec<RawFile>, place: &Place) -> &'a mut RawFile {
    let file = only(&place.file);
    let sheet = place.sheet.as_deref().map(only);
    let is_it = |raw: &RawFile| raw.r#match == file && raw.sheet == sheet;
    let own = match raw.iter().position(is_it) {
        Some(at) => raw.remove(at),
        None => RawFile {
            r#match: file,
            sheet,
            ..RawFile::default()
        },
    };
    raw.insert(0, own);
    &mut raw[0]
}

/// A pattern that fits `name` and nothing else.
///
/// The `/` makes it the whole path, so that `a.csv` is not `old/a.csv` too. For a sheet it makes it
/// a pattern and not the name, because the name itself would show the sheet to the agent.
fn only(name: &str) -> String {
    let mut pattern = String::new();
    for c in name.trim().chars() {
        if "?*[]{},\\".contains(c) {
            pattern.extend(['[', c, ']']);
        } else {
            pattern.push(c);
        }
    }
    format!("{{{pattern},/}}")
}

const ABOUT: &str = "\
# What the columns of your files hold. dingo-mask reads it for mask and unmask.
# The pattern {a.csv,/} is only the file a.csv in the folder itself, not one in a folder below.

";

/// The message of the parser without what it repeats of the file, which can be a name. That always
/// stands in quotes, and what was expected instead comes last.
fn without_names(message: &str) -> String {
    let (what, expected) = match message.rfind(", expected") {
        Some(at) => message.split_at(at),
        None => (message, ""),
    };
    let Some(quote) = what.find(['`', '"']) else {
        return message.to_owned();
    };
    let before = &what[..quote];
    let line = before.rsplit('\n').next().unwrap_or_default();
    // These only quote words of the format.
    let is_format = [NEEDS, "expected", "missing field"];
    if is_format.iter().any(|start| line.starts_with(start)) {
        return message.to_owned();
    }
    format!("{}{expected}", before.trim_end_matches([' ', ':']))
}

/// The rules that fit one table. Where several name the same thing, the first one counts.
#[derive(Clone)]
pub(crate) struct Table<'a>(Vec<&'a FileRules>);

impl<'a> Table<'a> {
    pub fn rule(&self, header: &str) -> Option<&'a Rule> {
        let key = header_key(header);
        self.0.iter().find_map(|rules| rules.columns.get(&key))
    }

    /// The row with the names of the columns, counted from 1.
    pub fn header_row(&self) -> u32 {
        self.given_header_row().unwrap_or(1)
    }

    pub fn given_header_row(&self) -> Option<u32> {
        self.0.iter().find_map(|rules| rules.raw.header_row)
    }

    pub fn style(&self) -> Style {
        self.given_style().unwrap_or(Style::Dot)
    }

    pub fn given_style(&self) -> Option<Style> {
        self.0.iter().find_map(|rules| rules.style)
    }

    pub fn delimiter(&self) -> Option<char> {
        self.0.iter().find_map(|rules| rules.raw.delimiter)
    }

    /// Whether comments, titles and other text outside the cells are free text. Without this they
    /// are hidden as a whole.
    pub fn other_text(&self) -> bool {
        let is_text = |rules: &&FileRules| rules.raw.other_text == Some(OtherText::Text);
        self.0.iter().any(is_text)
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

impl RawFile {
    /// Whether nothing is left of what an answer once put here.
    fn says_nothing(&self) -> bool {
        // The name of a sheet alone shows it to the agent.
        let is_pattern = |sheet: &String| sheet.starts_with('{');
        let own = Self {
            r#match: self.r#match.clone(),
            sheet: self.sheet.clone().filter(is_pattern),
            ..Self::default()
        };
        *self == own
    }
}

impl FileRules {
    /// `number` says which one it is, because a name of it must not be in an error.
    fn parse(raw: RawFile, number: usize) -> Result<Self> {
        let mut columns = BTreeMap::new();
        for (name, holds) in &raw.columns {
            let rule = holds.rule();
            let rule = rule.ok_or_else(|| Error::Rules(format!("{NEEDS} {CHOICES}")))?;
            if columns.insert(header_key(name), rule).is_some() {
                let why = format!("two columns of [[file]] number {number} have the same name");
                return Err(Error::Rules(why));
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
        let sheet = raw.sheet.as_deref().map(name_key);
        let sheet = sheet.map(|name| glob(&name).map(|glob| (name, glob)));
        Ok(Self {
            whole_path: raw.r#match.contains('/'),
            file: glob(&name_key(&raw.r#match))?,
            sheet: sheet.transpose()?,
            style,
            columns,
            raw,
        })
    }
}

fn glob(pattern: &str) -> Result<GlobMatcher> {
    let glob = GlobBuilder::new(pattern).literal_separator(true).build();
    glob.map(|glob| glob.compile_matcher())
        .map_err(|err| Error::Rules(format!("a pattern does not work: {}", err.kind())))
}

const NEEDS: &str = "a column needs";
const CHOICES: &str = "one of \"person\", \"company\", \"text\", \"keep\", \"multiply\", \"code\" \
                       or { kind = \"Label\" } with up to 12 letters";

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
                "line 3: a column needs",
            ),
            (
                "[[file]]\nmatch = \"*\"\ncolumns = { A = { kind = \"a_1\" } }",
                "line 3: a column needs",
            ),
            (
                "[[file]]\nmatch = \"*\"\ncolumns = { A = \"keep\", a = \"text\" }",
                "the same name",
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
