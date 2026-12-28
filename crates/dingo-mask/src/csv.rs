//! Csv files. Everything that is not replaced stays as it was, byte for byte.

use std::ops::Range;

use crate::number::{self, Style};
use crate::product;
use crate::rules::{Rule, Table};
use crate::turn::{column_letters, header, Cell, Refusal, Turn};
use crate::xlsx::Notes;

struct Field {
    range: Range<usize>,
    quoted: bool,
}

impl Field {
    fn value(&self, text: &str) -> String {
        let raw = &text[self.range.clone()];
        if self.quoted {
            raw[1..raw.len() - 1].replace("\"\"", "\"")
        } else {
            raw.to_owned()
        }
    }
}

/// Turns the file.
pub(crate) fn turn(
    turn: &mut dyn Turn,
    text: &str,
    rules: &Table<'_>,
    notes: &mut Notes,
) -> Result<String, Refusal> {
    let (delimiter, start) = delimiter(text, rules, rules.header_row());
    let records = records(text, start, delimiter)?;
    let header_at = rules.header_row() as usize - 1;
    let names = records.get(header_at).into_iter().flatten();
    let names: Vec<_> = names.map(|field| turn.real(&field.value(text))).collect();
    let rules = &rules.clone().with_header(&names);
    let headers: Vec<Option<&Rule>> = names.iter().map(|name| rules.rule(name)).collect();
    let mut turned = String::with_capacity(text.len());
    let mut end = 0;
    for (at, record) in records.iter().enumerate() {
        let values: Vec<_> = record.iter().map(|field| field.value(text)).collect();
        let rule = |column: usize| headers.get(column).copied().flatten();
        if at > header_at {
            let cells = values.iter().enumerate();
            turn.row(&mut cells.filter_map(|(at, value)| Some((rule(at)?, &**value))));
        }
        for (column, (field, value)) in record.iter().zip(&values).enumerate() {
            let rule = rule(column);
            let new = if at == header_at {
                header(turn, rule.is_some(), value)
            } else {
                let rule = rule.filter(|_| at > header_at);
                turn.cell(rule, Cell::Plain(value, rules.style()))
                    .map(|cell| cell.into_string())
            };
            if !value.trim().is_empty() {
                if at < header_at {
                    notes.unruled.insert("the rows above the header".to_owned());
                } else if rule.is_none() {
                    let place = format!("column {}", column_letters(column as u32));
                    notes.unruled.insert(place);
                } else if at == header_at
                    && rule == Some(&Rule::Multiply)
                    && product::is_counted(&turn.real(value))
                {
                    let place = format!("column {}", column_letters(column as u32));
                    notes.counted.insert(place);
                }
            }
            let Some(new) = new else { continue };
            turned.push_str(&text[end..field.range.start]);
            if field.quoted || new.contains([delimiter, '"', '\n', '\r']) {
                turned.push_str(&format!("\"{}\"", new.replace('"', "\"\"")));
            } else {
                turned.push_str(&new);
            }
            end = field.range.end;
        }
    }
    turned.push_str(&text[end..]);
    Ok(turned)
}

/// The text of every cell.
pub(crate) fn cells(text: &str, rules: &Table<'_>) -> Result<Vec<String>, Refusal> {
    let rows = rows(text, rules, rules.header_row())?;
    Ok(rows.into_iter().flatten().collect())
}

/// The text of the cells in each row, as [`turn`] reads them when the names of the columns are in
/// `header_row`.
pub(crate) fn rows(
    text: &str,
    rules: &Table<'_>,
    header_row: u32,
) -> Result<Vec<Vec<String>>, Refusal> {
    let (delimiter, start) = delimiter(text, rules, header_row);
    read(text, start, delimiter)
}

/// The same when nobody knows yet where the header is. A title above it has no delimiter, so most
/// of the first `lines` decide.
pub(crate) fn rows_without_header(
    text: &str,
    rules: &Table<'_>,
    lines: usize,
) -> Result<Vec<Vec<String>>, Refusal> {
    let (first, start) = delimiter(text, rules, 1);
    let guesses: Vec<char> = text.lines().take(lines).filter_map(guess).collect();
    let count = |one: char| guesses.iter().filter(|other| **other == one).count();
    let usual = guesses.iter().copied().max_by_key(|one| count(*one));
    let is_given = start > 0 || rules.delimiter().is_some();
    read(text, start, usual.filter(|_| !is_given).unwrap_or(first))
}

fn read(text: &str, start: usize, delimiter: char) -> Result<Vec<Vec<String>>, Refusal> {
    let records = records(text, start, delimiter)?;
    let rows = records.iter();
    let rows = rows.map(|record| record.iter().map(|field| field.value(text)).collect());
    Ok(rows.collect())
}

/// Whether a cell is a number and nothing else, which its rule left or changed.
pub(crate) fn is_number(cell: &str) -> bool {
    let is = |style| number::is_number(cell.trim(), style);
    is(Style::Dot) || is(Style::Comma)
}

/// The delimiter, and where the table starts. A wrong guess hides everything, because then no
/// column has the name that a rule has.
fn delimiter(text: &str, rules: &Table<'_>, header_row: u32) -> (char, usize) {
    // Excel writes and reads this line.
    if let Some(rest) = text.strip_prefix("sep=") {
        let mut chars = rest.chars();
        if let (Some(delimiter), Some('\r' | '\n')) = (chars.next(), chars.next()) {
            let line = text.find('\n').map_or(text.len(), |at| at + 1);
            return (delimiter, line);
        }
    }
    let line = text.lines().nth(header_row as usize - 1);
    let guess = || line.and_then(guess).unwrap_or(',');
    (rules.delimiter().unwrap_or_else(guess), 0)
}

/// The delimiter that `line` has most often, if it has one.
fn guess(line: &str) -> Option<char> {
    let mut quoted = false;
    let mut counts = [(';', 0), ('\t', 0), ('|', 0), (',', 0)];
    for c in line.chars() {
        quoted ^= c == '"';
        for (delimiter, count) in &mut counts {
            *count += u32::from(c == *delimiter && !quoted);
        }
    }
    let (delimiter, count) = counts.into_iter().max_by_key(|(_, count)| *count)?;
    (count > 0).then_some(delimiter)
}

fn records(text: &str, start: usize, delimiter: char) -> Result<Vec<Vec<Field>>, Refusal> {
    let bytes = text.as_bytes();
    let delimiter =
        u8::try_from(delimiter).map_err(|_| Refusal::new("its delimiter is not known"))?;
    let ends = |byte: u8| byte == delimiter || byte == b'\n' || byte == b'\r';
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut at = start;
    while at < bytes.len() || !record.is_empty() {
        let from = at;
        let quoted = bytes.get(at) == Some(&b'"');
        if quoted {
            at += 1;
            loop {
                match (bytes.get(at), bytes.get(at + 1)) {
                    (Some(b'"'), Some(b'"')) => at += 2,
                    (Some(b'"'), _) => break at += 1,
                    (Some(_), _) => at += 1,
                    (None, _) => return Err(Refusal::new("a quote in it is never closed")),
                }
            }
            if bytes.get(at).is_some_and(|byte| !ends(*byte)) {
                return Err(Refusal::new("a quoted field in it goes on after the quote"));
            }
        } else {
            while bytes.get(at).is_some_and(|byte| !ends(*byte)) {
                at += 1;
            }
        }
        record.push(Field {
            range: from..at,
            quoted,
        });
        match bytes.get(at) {
            Some(byte) if *byte == delimiter => {
                at += 1;
                continue;
            }
            Some(b'\r') if bytes.get(at + 1) == Some(&b'\n') => at += 2,
            Some(_) => at += 1,
            None => {}
        }
        records.push(std::mem::take(&mut record));
    }
    Ok(records)
}
