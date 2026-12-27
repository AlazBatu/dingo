//! Formulas name sheets, tables and columns, and hold text and numbers of their own.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::sheet::{cell_place, Sheet};
use crate::product;
use crate::pseudonym::{COLUMN, NAME, SHEET, TABLE};
use crate::rules::{header_key, Rule};
use crate::turn::{header, Cell, Refusal, Turn, Turned};

/// What the formulas of one workbook can point to.
#[derive(Default)]
pub struct Names {
    /// Sheets that keep their name.
    pub shown_sheets: HashSet<String>,
    /// Columns that a rule names in some sheet.
    pub ruled_columns: HashSet<String>,
    /// Defined names and tables, in the spelling of [`header_key`].
    pub defined: HashSet<String>,
    /// Columns with the rule `multiply`, by their sheet and by their heading.
    pub multiplied: HashSet<(String, u32)>,
    pub multiplied_headers: HashSet<String>,
    /// How each sheet, column and other name is written where it is made, by its label and its
    /// [`header_key`]. A formula can use other capitals, and has to find it all the same.
    pub spelled: HashMap<(&'static str, String), String>,
}

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is constant")
}

/// Names that the program gives by itself. They tell nothing.
static GENERIC: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?ix)^(?:
            _xl(?:nm|fn|ws|eta)\..*
            | (?:sheet|sayfa|table|tablo|chart|grafik|pivottable|textbox|comment|picture|resim)\x20?[0-9]*
            | (?:table|pivot|slicer|timeslicer)style(?:light|medium|dark)[0-9]+
            | office(?:\x20(?:theme|temasi|teması))?(?:\x20[0-9]{4}\x20-\x20[0-9]{4})?
        )$",
    )
});
static CELL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?i:\$?[a-z]{1,3}(?:\$?[0-9]{1,7})?|\$[0-9]{1,7}|true|false)$"));
/// The codes of `TEXT(A1;"gg.aa.yyyy")`, which hold no name.
static FORMAT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"^(?:(?:d{1,4}|m{1,4}|y{2,4}|h{1,2}|s{1,2}|g{1,4}|a{1,4}|[0#?]+)(?:[-.,:/ ]+|$))+%?$")
});

pub fn is_generic(name: &str) -> bool {
    GENERIC.is_match(name)
}

/// The formula without what points to cells. `ALI5` is a cell there and no name.
pub fn without_places(formula: &str) -> String {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"(?x)( "(?:[^"]|"")*" | '(?:[^']|'')*' )
            | \$?\b[A-Z]{1,3}\$?[0-9]{1,7}\b
            | \$?\b[A-Z]{1,3}:\$?[A-Z]{1,3}\b"#,
        )
    });
    let kept =
        |found: &regex::Captures<'_>| found.get(1).map_or("$", |text| text.as_str()).to_owned();
    PLACE.replace_all(formula, kept).into_owned()
}

/// A name that is hidden unless the program gave it.
fn named(turn: &mut dyn Turn, label: &'static str, name: &str) -> Option<String> {
    if turn.masking() && is_generic(name) {
        return None;
    }
    turn.whole(label, name)
}

impl Names {
    pub fn made(&mut self, label: &'static str, name: &str) {
        let known = self.spelled.entry((label, header_key(name)));
        known.or_insert_with(|| name.to_owned());
    }

    fn spelled<'a>(&'a self, turn: &dyn Turn, label: &'static str, name: &'a str) -> &'a str {
        let made = self.spelled.get(&(label, header_key(name)));
        made.filter(|_| turn.masking()).map_or(name, String::as_str)
    }

    /// Whether a formula in `sheet` multiplies or divides two numbers that have the secret factor.
    pub fn crosses(&self, sheet: &str, formula: &str) -> bool {
        static COLUMNS: LazyLock<Regex> = LazyLock::new(|| {
            pattern(r"^\$?([A-Za-z]{1,3})\$?[0-9]{0,7}(?::\$?([A-Za-z]{1,3})\$?[0-9]{0,7})?$")
        });
        product::crosses(formula, &|place| {
            if let Some((_, columns)) = place.split_once('[') {
                let mut names = columns.split(['[', ']', '@', ',', ':']);
                return names.any(|name| self.multiplied_headers.contains(&header_key(name)));
            }
            let (sheet, cells) = place.rsplit_once('!').unwrap_or((sheet, place));
            let sheet = sheet.trim_matches('\'').replace("''", "'");
            let Some(found) = COLUMNS.captures(cells) else {
                return false;
            };
            let column = |at: usize| Some(cell_place(&format!("{}1", found.get(at)?.as_str()))?.1);
            let Some(first) = column(1) else {
                return false;
            };
            let last = column(2).unwrap_or(first);
            let key = header_key(&sheet);
            (first..=last.min(first + 1000))
                .any(|column| self.multiplied.contains(&(key.clone(), column)))
        })
    }

    /// A defined name or a table.
    pub fn name(&self, turn: &mut dyn Turn, label: &'static str, name: &str) -> Option<String> {
        let name = self.spelled(turn, NAME, name);
        named(turn, label, name)
    }

    pub fn sheet(&self, turn: &mut dyn Turn, name: &str) -> Option<String> {
        let name = self.spelled(turn, SHEET, name);
        if self.shown_sheets.contains(name) {
            turn.show(name);
            turn.free(name)?;
        }
        named(turn, SHEET, name)
    }

    pub fn column(&self, turn: &mut dyn Turn, name: &str) -> Option<String> {
        let name = self.spelled(turn, COLUMN, name);
        let ruled = self.ruled_columns.contains(&header_key(name));
        header(turn, ruled, name)
    }

    /// The heading of a column of `sheet`. A year can be one, and stays a number.
    pub fn header(
        &self,
        turn: &mut dyn Turn,
        sheet: &Sheet<'_>,
        column: u32,
        heading: Cell<'_>,
    ) -> Option<Turned> {
        let ruled = matches!(sheet.columns.get(&column), Some(Some(_)));
        match heading {
            Cell::Text(text) | Cell::Marked(text) if turn.masking() => {
                header(turn, ruled, text).map(Turned::Text)
            }
            Cell::Number(text) if ruled && turn.free(text).is_none() => None,
            heading => turn.cell(None, heading),
        }
    }

    /// Turns a formula. `rule` is the one of the column it stands in: text and numbers in the
    /// formula are only shown where the user shows the results.
    pub fn formula(
        &self,
        turn: &mut dyn Turn,
        rule: Option<&Rule>,
        formula: &str,
    ) -> Result<Option<String>, Refusal> {
        let mut parser = Parser {
            names: self,
            turn,
            rule: rule.filter(|rule| matches!(rule, Rule::Keep | Rule::Text)),
            rest: formula,
            out: String::with_capacity(formula.len()),
        };
        parser.run()?;
        let turned = parser.out;
        Ok((turned != formula).then_some(turned))
    }
}

struct Parser<'a> {
    names: &'a Names,
    turn: &'a mut dyn Turn,
    rule: Option<&'a Rule>,
    rest: &'a str,
    out: String,
}

fn outside() -> Refusal {
    Refusal::new("a formula in it points to another workbook")
}

fn unreadable() -> Refusal {
    Refusal::new("a formula in it cannot be read")
}

impl<'a> Parser<'a> {
    fn run(&mut self) -> Result<(), Refusal> {
        while let Some(c) = self.rest.chars().next() {
            match c {
                '"' => self.text()?,
                '\'' => self.quoted_sheet()?,
                '[' => self.columns()?,
                '#' => {
                    let end = |c: char| !c.is_alphanumeric() && !matches!(c, '#' | '/' | '!' | '?');
                    let error = self.take_until(end);
                    self.out.push_str(error);
                }
                c if c.is_ascii_digit() || c == '.' => self.number(),
                c if c.is_alphabetic() || matches!(c, '_' | '$' | '\\') => self.name(),
                c => {
                    self.out.push(c);
                    self.rest = &self.rest[c.len_utf8()..];
                }
            }
        }
        Ok(())
    }

    fn take(&mut self, length: usize) -> &'a str {
        let (taken, rest) = self.rest.split_at(length);
        self.rest = rest;
        taken
    }

    fn take_until(&mut self, end: impl Fn(char) -> bool) -> &'a str {
        self.take(self.rest.find(end).unwrap_or(self.rest.len()))
    }

    /// The content of a part in quotes, where a doubled quote is one.
    fn unquote(&mut self, quote: char) -> Result<String, Refusal> {
        let mut content = String::new();
        self.take(1);
        loop {
            let end = self.rest.find(quote).ok_or_else(unreadable)?;
            content.push_str(self.take(end));
            self.take(1);
            if !self.rest.starts_with(quote) {
                return Ok(content);
            }
            content.push(quote);
            self.take(1);
        }
    }

    fn text(&mut self) -> Result<(), Refusal> {
        let text = self.unquote('"')?;
        let plain = !text.contains(char::is_alphanumeric) || FORMAT.is_match(&text);
        let turned = if self.turn.masking() && plain {
            None
        } else {
            self.turn.cell(self.rule, Cell::Text(&text))
        };
        match turned {
            Some(Turned::Number(number)) => self.out.push_str(&number),
            turned => {
                let text = turned.map_or(text, Turned::into_string);
                self.out
                    .push_str(&format!("\"{}\"", text.replace('"', "\"\"")));
            }
        }
        Ok(())
    }

    fn number(&mut self) {
        let rest = self.rest.as_bytes();
        let digits = |from: usize| {
            let more = rest[from..].iter();
            from + more
                .take_while(|b| b.is_ascii_digit() || **b == b'.')
                .count()
        };
        let mut length = digits(0);
        if matches!(rest.get(length), Some(b'E' | b'e')) {
            let sign = usize::from(matches!(rest.get(length + 1), Some(b'+' | b'-')));
            let end = digits(length + 1 + sign);
            if end > length + 1 + sign {
                length = end;
            }
        }
        let number = self.take(length);
        // `5:7` are rows. Small whole numbers count places, months and percents.
        let is_row = self.out.ends_with(':') || self.rest.starts_with(':');
        let small = number.parse::<u16>().is_ok_and(|n| n <= 100 || n == 1000);
        if self.turn.masking() && !is_row && !small && self.rule.is_none() {
            if let Some(hidden) = self.turn.cell(None, Cell::Number(number)) {
                self.out.push_str(&format!("\"{}\"", hidden.into_string()));
                return;
            }
        }
        self.out.push_str(number);
    }

    fn quoted_sheet(&mut self) -> Result<(), Refusal> {
        let name = self.unquote('\'')?;
        if self.turn.masking() && name.contains(['[', '\\', '/']) {
            return Err(outside());
        }
        // `'Ocak:Mart'!A1` goes through several sheets.
        let sheets = name.split(':').map(|sheet| {
            let turned = self.names.sheet(self.turn, sheet);
            turned.unwrap_or_else(|| sheet.to_owned())
        });
        let sheets = sheets.collect::<Vec<_>>().join(":");
        self.out
            .push_str(&format!("'{}'", sheets.replace('\'', "''")));
        Ok(())
    }

    fn name(&mut self) {
        let end = |c: char| {
            !c.is_alphanumeric()
                && !matches!(c, '_' | '.' | '$' | '\\' | '?' | '\u{300}'..='\u{36f}')
        };
        let name = self.take_until(end);
        // A parameter of LAMBDA or LET, which the user named.
        if let Some(own) = name.strip_prefix("_xlpm.") {
            let turned = self.turn.whole(NAME, own);
            self.out.push_str("_xlpm.");
            self.out.push_str(turned.as_deref().unwrap_or(own));
            return;
        }
        let turned = if self.rest.starts_with('!') {
            self.names.sheet(self.turn, name).map(|sheet| {
                let simple = |c: char| c.is_alphanumeric() || c == '_';
                if sheet.chars().all(simple) && !sheet.starts_with(|c: char| c.is_ascii_digit()) {
                    sheet
                } else {
                    format!("'{}'", sheet.replace('\'', "''"))
                }
            })
        } else if self.names.defined.contains(&header_key(name)) || !self.turn.masking() {
            self.names.name(self.turn, NAME, name)
        } else if self.rest.starts_with('(') || CELL.is_match(name) {
            None
        } else {
            let label = if self.rest.starts_with('[') {
                TABLE
            } else {
                NAME
            };
            self.names.name(self.turn, label, name)
        };
        self.out.push_str(turned.as_deref().unwrap_or(name));
    }

    /// `[Tutar]`, `[@Tutar]` or `[[#This Row],[Tutar]:[Adet]]` after the name of a table.
    fn columns(&mut self) -> Result<(), Refusal> {
        self.out.push('[');
        self.take(1);
        // As it is written, and without the `'` before special signs.
        let (mut raw, mut name) = (String::new(), String::new());
        while let Some(c) = self.rest.chars().next() {
            if c == '[' {
                self.out.push_str(&raw);
                raw.clear();
                name.clear();
                self.columns()?;
                continue;
            }
            raw.push_str(self.take(c.len_utf8()));
            match c {
                ']' => {
                    raw.pop();
                    self.column(&raw, &name)?;
                    self.out.push(']');
                    return Ok(());
                }
                '\'' => {
                    let next = self.rest.chars().next().ok_or_else(unreadable)?;
                    raw.push_str(self.take(next.len_utf8()));
                    name.push(next);
                }
                c => name.push(c),
            }
        }
        Err(unreadable())
    }

    fn column(&mut self, raw: &str, name: &str) -> Result<(), Refusal> {
        let is_book = !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit());
        if self.turn.masking() && is_book {
            return Err(outside());
        }
        let separators = name.trim().chars().all(|c| matches!(c, ',' | ':' | ';'));
        let special = ["#This Row", "#Headers", "#Data", "#Totals", "#All"].contains(&raw);
        if separators || special {
            self.out.push_str(raw);
            return Ok(());
        }
        let this_row = raw.starts_with('@');
        let name = if this_row { &name[1..] } else { name };
        match self.names.column(self.turn, name) {
            None => self.out.push_str(raw),
            Some(turned) => {
                self.out.push_str(if this_row { "@" } else { "" });
                for c in turned.chars() {
                    if matches!(c, '[' | ']' | '#' | '\'' | '@') {
                        self.out.push('\'');
                    }
                    self.out.push(c);
                }
            }
        }
        Ok(())
    }
}
