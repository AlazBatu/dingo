//! Cells and shared strings.

use std::collections::BTreeMap;
use std::ops::Range;

use super::formula::Names;
use super::xml::{escape, Edits, Xml};
use super::Notes;
use crate::product;
use crate::rules::{Rule, Table};
use crate::turn::{column_letters, Cell, Refusal, Turn, Turned};

/// One sheet and what the rules say about it.
pub struct Sheet<'r> {
    /// The name in the file, which can be a pseudonym.
    pub name: String,
    pub part: String,
    pub rules: Table<'r>,
    /// The rule of each column by its number from 0.
    pub columns: BTreeMap<u32, Option<&'r Rule>>,
}

pub enum Place<'r> {
    Header,
    Data(Option<&'r Rule>),
}

impl<'r> Sheet<'r> {
    pub fn place(&self, row: u32, column: u32) -> Place<'r> {
        let header = self.rules.header_row();
        if row == header {
            Place::Header
        } else if row < header {
            Place::Data(None)
        } else {
            Place::Data(self.columns.get(&column).copied().flatten())
        }
    }
}

/// `(row from 1, column from 0)` of `B7` or `$B$7`.
pub fn cell_place(name: &str) -> Option<(u32, u32)> {
    let name = name.replace('$', "");
    let letters = name.bytes().take_while(u8::is_ascii_alphabetic).count();
    let column = name[..letters].bytes().try_fold(0_u32, |column, byte| {
        let digit = u32::from(byte.to_ascii_uppercase() - b'A') + 1;
        column.checked_mul(26)?.checked_add(digit)
    })?;
    Some((name[letters..].parse().ok()?, column.checked_sub(1)?))
}

/// Text in one or more pieces, each with its own look.
pub struct Runs {
    pieces: Vec<(Option<Range<usize>>, String)>,
    pub text: String,
}

impl Runs {
    /// The `t` elements below the element at `at`.
    pub fn below(xml: &Xml<'_>, at: usize) -> Result<Self, Refusal> {
        if xml.below(at, "rPh").next().is_some() {
            return Err(Refusal::new(
                "a text in it has a second spelling for its sound",
            ));
        }
        let pieces = xml.below(at, "t");
        let pieces = pieces.map(|t| Ok((xml.inner(t)?, xml.inner_text(t)?.into_owned())));
        let pieces = pieces.collect::<Result<Vec<_>, Refusal>>()?;
        let text = pieces.iter().map(|(_, text)| text.as_str()).collect();
        Ok(Self { pieces, text })
    }

    /// Writes `new`, which `turn` made of the whole text. Each piece keeps its look when the pieces
    /// alone give the same text.
    pub fn set(&self, turn: &mut dyn Turn, edits: &mut Edits, new: &str) {
        if self.pieces.len() < 2 {
            return self.set_as_one(edits, new);
        }
        let pieces = self.pieces.iter();
        let alone = pieces.map(|(_, piece)| turn.free(piece).unwrap_or_else(|| piece.clone()));
        let alone: Vec<_> = alone.collect();
        if alone.concat() != new {
            return self.set_as_one(edits, new);
        }
        for ((range, piece), alone) in self.pieces.iter().zip(alone) {
            if let Some(range) = range.as_ref().filter(|_| *piece != alone) {
                edits.text(range.clone(), &alone);
            }
        }
    }

    /// A name goes from one piece into the next. What is the same at both ends of the text keeps
    /// its look; the rest goes into the piece where the change starts.
    fn set_as_one(&self, edits: &mut Edits, new: &str) {
        let same = |pairs: &mut dyn Iterator<Item = (char, char)>| -> usize {
            pairs
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a.len_utf8())
                .sum()
        };
        let old = self.text.as_str();
        let mut start = same(&mut old.chars().zip(new.chars()));
        let mut end = same(&mut old[start..].chars().rev().zip(new[start..].chars().rev()));
        // Two pseudonyms can share digits, which is no reason to cut a word in two.
        let in_word = |c: &char| c.is_alphanumeric() || *c == '_';
        while let Some(c) = old[..start].chars().next_back().filter(in_word) {
            start -= c.len_utf8();
        }
        while let Some(c) = old[old.len() - end..].chars().next().filter(in_word) {
            end -= c.len_utf8();
        }
        let (middle, end) = (&new[start..new.len() - end], old.len() - end);
        let mut middle = Some(middle);
        let mut from = 0;
        let last = self.pieces.iter().rposition(|(range, _)| range.is_some());
        for (index, (range, piece)) in self.pieces.iter().enumerate() {
            let to = from + piece.len();
            let mut text = old[from..to.min(start).max(from)].to_owned();
            if (start < to || Some(index) == last) && range.is_some() {
                text.push_str(middle.take().unwrap_or_default());
            }
            text.push_str(&old[from.max(end).min(to)..to]);
            if let Some(range) = range.as_ref().filter(|_| text != *piece) {
                edits.text(range.clone(), &text);
            }
            from = to;
        }
    }
}

/// The strings that cells of all sheets share. A cell is only changed itself when another one
/// with the same string becomes something else.
pub struct Strings {
    items: Vec<Runs>,
    /// What each string becomes, as soon as a cell has used it.
    new: Vec<Option<Option<String>>>,
}

impl Strings {
    pub fn read(xml: Option<&Xml<'_>>) -> Result<Self, Refusal> {
        let items = xml.map_or(Ok(Vec::new()), |xml| {
            xml.all("si")
                .map(|at| Runs::below(xml, at))
                .collect::<Result<Vec<_>, _>>()
        })?;
        let new = items.iter().map(|_| None).collect();
        Ok(Self { items, new })
    }

    fn get(&self, index: &str) -> Option<(usize, &str)> {
        let index = index.trim().parse().ok()?;
        Some((index, &self.items.get(index)?.text))
    }

    /// Whether the cell can go on using the string.
    fn becomes(&mut self, index: usize, new: Option<&str>) -> bool {
        let wanted = new.map(str::to_owned);
        *self.new[index].get_or_insert(wanted) == new.map(str::to_owned)
    }

    /// Strings that no cell uses are left from deleted cells, and nothing says what they are.
    pub fn finish(self, turn: &mut dyn Turn) -> Edits {
        let mut edits = Edits::default();
        for (runs, new) in self.items.iter().zip(self.new) {
            let turned = new.unwrap_or_else(|| {
                turn.cell(None, Cell::Text(&runs.text))
                    .map(Turned::into_string)
            });
            if let Some(new) = turned {
                runs.set(turn, &mut edits, &new);
            }
        }
        edits
    }
}

struct CellAt {
    open: usize,
    close: usize,
    row: u32,
    column: u32,
}

fn cells(xml: &Xml<'_>) -> Result<Vec<CellAt>, Refusal> {
    let mut cells = Vec::new();
    let (mut row, mut column) = (0, 0);
    let mut at = 0;
    while at < xml.tokens.len() {
        if xml.is_open(at, "row") {
            let given = xml.attr(at, "r")?.and_then(|row| row.trim().parse().ok());
            row = given.unwrap_or(row + 1);
            column = 0;
        } else if xml.is_open(at, "c") {
            let place = xml.attr(at, "r")?;
            if let Some(place) = place {
                let place = cell_place(&place);
                (row, column) = place.ok_or(Refusal::new("a cell in it has no readable place"))?;
            }
            let close = xml.close(at);
            cells.push(CellAt {
                open: at,
                close,
                row,
                column,
            });
            column += 1;
            at = close;
        }
        at += 1;
    }
    Ok(cells)
}

fn child(xml: &Xml<'_>, cell: &CellAt, name: &str) -> Option<usize> {
    (cell.open + 1..cell.close).find(|at| xml.is_open(*at, name))
}

/// The text of the cells in the header row, by column, and whether [`texts`] has it too.
pub fn headers(
    xml: &Xml<'_>,
    strings: &Strings,
    header_row: u32,
) -> Result<BTreeMap<u32, (String, bool)>, Refusal> {
    let mut headers = BTreeMap::new();
    for cell in cells(xml)?.iter().filter(|cell| cell.row == header_row) {
        if let Some(text) = cell_text(xml, strings, cell)? {
            headers.insert(cell.column, (text, !is_fixed(xml, cell)?));
        }
    }
    Ok(headers)
}

/// Whether a cell has True, False or an error in it, which masking never changes.
fn is_fixed(xml: &Xml<'_>, cell: &CellAt) -> Result<bool, Refusal> {
    Ok(matches!(
        xml.attr(cell.open, "t")?.as_deref(),
        Some("b" | "e")
    ))
}

/// The text of every cell that masking can change, with its row and column.
pub fn texts(xml: &Xml<'_>, strings: &Strings) -> Result<Vec<(u32, u32, String)>, Refusal> {
    let mut texts = Vec::new();
    for cell in cells(xml)? {
        if is_fixed(xml, &cell)? {
            continue;
        }
        if let Some(text) = cell_text(xml, strings, &cell)? {
            texts.push((cell.row, cell.column, text));
        }
    }
    Ok(texts)
}

fn cell_text(xml: &Xml<'_>, strings: &Strings, cell: &CellAt) -> Result<Option<String>, Refusal> {
    Ok(match (child(xml, cell, "v"), child(xml, cell, "is")) {
        (_, Some(inline)) => Some(Runs::below(xml, inline)?.text),
        (Some(value), None) => {
            let value = xml.inner_text(value)?;
            Some(if xml.attr(cell.open, "t")?.as_deref() == Some("s") {
                let text = strings.get(&value).map(|(_, text)| text.to_owned());
                text.unwrap_or_default()
            } else {
                value.into_owned()
            })
        }
        (None, None) => None,
    })
}

pub struct Cells<'a, 'r> {
    pub xml: &'a Xml<'a>,
    pub sheet: &'a Sheet<'r>,
    pub names: &'a Names,
    pub strings: &'a mut Strings,
    pub edits: &'a mut Edits,
    pub notes: &'a mut Notes,
}

impl Cells<'_, '_> {
    /// Turns every cell, and tells whether one of them has a formula.
    pub fn turn(&mut self, turn: &mut dyn Turn) -> Result<bool, Refusal> {
        let mut formulas = false;
        let cells = cells(self.xml)?;
        let mut row = None;
        for (at, cell) in cells.iter().enumerate() {
            if row != Some(cell.row) {
                row = Some(cell.row);
                self.row(turn, &cells[at..])?;
            }
            let formula = child(self.xml, cell, "f");
            formulas |= formula.is_some();
            let place = self.sheet.place(cell.row, cell.column);
            let rule = match &place {
                Place::Header => None,
                Place::Data(rule) => *rule,
            };
            let range = formula.map(|at| self.xml.inner(at)).transpose()?;
            if let Some(range) = range.flatten() {
                let text = self.xml.decoded(&range)?;
                if turn.notes() && self.names.crosses(&self.sheet.name, &text) {
                    let column = format!("column {}", column_letters(cell.column));
                    let place = self.place_name(turn, &column);
                    self.notes.crossed.insert(place);
                }
                if let Some(new) = self.names.formula(turn, rule, &text)? {
                    self.edits.text(range, &new);
                }
            }
            self.value(turn, cell, &place)?;
        }
        Ok(formulas)
    }

    /// Tells `turn` about the names in the row that starts with the first of `cells`.
    fn row(&self, turn: &mut dyn Turn, cells: &[CellAt]) -> Result<(), Refusal> {
        let mut named = Vec::new();
        for cell in cells.iter().take_while(|cell| cell.row == cells[0].row) {
            if let Place::Data(Some(rule @ Rule::Kind(_))) = self.sheet.place(cell.row, cell.column)
            {
                if let Some(text) = cell_text(self.xml, self.strings, cell)? {
                    named.push((rule, text));
                }
            }
        }
        turn.row(&mut named.iter().map(|(rule, text)| (*rule, &**text)));
        Ok(())
    }

    fn value(
        &mut self,
        turn: &mut dyn Turn,
        cell: &CellAt,
        place: &Place<'_>,
    ) -> Result<(), Refusal> {
        let xml = self.xml;
        let kind = xml.attr(cell.open, "t")?.unwrap_or("n".into());
        let inline = child(xml, cell, "is");
        let value = child(xml, cell, "v");
        let known = |at: usize| ["f", "v", "is"].iter().any(|name| xml.is_open(at, name));
        let mut children = Vec::new();
        let mut at = cell.open + 1;
        while at < cell.close {
            children.push(at);
            at = xml.close(at) + 1;
        }
        let blank = |at: usize| xml.text[xml.tokens[at].range.clone()].trim().is_empty();
        let odd = children.iter().any(|at| !known(*at) && !blank(*at));
        if turn.masking()
            && (odd
                || inline.is_some() && kind != "inlineStr"
                // Without both it is an empty text, which some programs write for an empty cell.
                || value.is_some() && kind == "inlineStr")
        {
            return Err(Refusal::new("a cell in it is built in an unknown way"));
        }
        let raw = value.map_or(Ok("".into()), |at| xml.inner_text(at))?;
        let content_at = value.map(|at| xml.inner(at)).transpose()?.flatten();
        let runs = inline.map(|at| Runs::below(xml, at)).transpose()?;
        let shared = match &*kind {
            "s" => {
                let missing = Refusal::new("a cell in it points to a text that is not there");
                Some(self.strings.get(&raw).ok_or(missing)?)
            }
            _ => None,
        };
        let text = match (&runs, &shared) {
            (Some(runs), _) => runs.text.as_str(),
            (_, Some((_, text))) => text,
            _ => &raw,
        }
        .to_owned();
        let shared = shared.map(|(index, _)| index);
        let content = match &*kind {
            "b" | "e" => return Ok(()),
            "n" => Cell::Number(&text),
            "str" => Cell::Marked(&text),
            "s" | "inlineStr" => Cell::Text(&text),
            // A date as text, which only strict files have.
            _ if !turn.masking() => return Ok(()),
            _ => return Err(Refusal::new("a cell in it has a rare type")),
        };
        self.note_unruled(turn, cell, place, &text);
        let new = match place {
            Place::Header => self.names.header(turn, self.sheet, cell.column, content),
            Place::Data(rule) => turn.cell(*rule, content),
        };
        if let Some(index) = shared {
            let same = match &new {
                None => self.strings.becomes(index, None),
                Some(Turned::Text(new)) => self.strings.becomes(index, Some(new)),
                Some(Turned::Number(_)) => false,
            };
            if same {
                return Ok(());
            }
        }
        match new {
            Some(Turned::Number(number)) => {
                let prefix = xml.prefix(cell.open);
                if let Some(at) = content_at {
                    self.edits.text(at, &number);
                } else if let Some(at) = inline {
                    let whole = xml.tokens[at].range.start..xml.tokens[xml.close(at)].range.end;
                    self.edits
                        .raw(whole, format!("<{prefix}v>{number}</{prefix}v>"));
                }
                if let Some(attr) = xml.attrs(cell.open).iter().find(|attr| attr.name == "t") {
                    self.edits.raw(xml.whole_attr(attr), "");
                }
            }
            // The other cells with this string became something else, so this one gets its own.
            new if shared.is_some() => {
                let new = new.map_or(text, Turned::into_string);
                let Some(at) = value else { return Ok(()) };
                let whole = xml.tokens[at].range.start..xml.tokens[xml.close(at)].range.end;
                let (prefix, new) = (xml.prefix(cell.open), escape(&new, None));
                self.edits.raw(
                    whole,
                    format!(
                        "<{prefix}is><{prefix}t xml:space=\"preserve\">{new}</{prefix}t></{prefix}is>"
                    ),
                );
                self.set_type(cell, "inlineStr");
            }
            Some(Turned::Text(new)) => {
                if let Some(runs) = &runs {
                    runs.set(turn, self.edits, &new);
                } else if let Some(at) = content_at {
                    self.edits.text(at, &new);
                    if &*kind != "str" {
                        self.set_type(cell, "str");
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    fn set_type(&mut self, cell: &CellAt, kind: &str) {
        let xml = self.xml;
        if let Some(attr) = xml.attrs(cell.open).iter().find(|attr| attr.name == "t") {
            self.edits.attr(xml, attr, kind);
        } else {
            let end = xml.tokens[cell.open].range.end - 1;
            self.edits.raw(end..end, format!(" t=\"{kind}\""));
        }
    }

    fn note_unruled(&mut self, turn: &mut dyn Turn, cell: &CellAt, place: &Place<'_>, text: &str) {
        if !turn.notes() || text.trim().is_empty() {
            return;
        }
        let is_multiplied = matches!(
            self.sheet.columns.get(&cell.column),
            Some(Some(Rule::Multiply))
        );
        if matches!(place, Place::Header) && is_multiplied && product::is_counted(text) {
            let place = self.place_name(turn, &format!("column {}", column_letters(cell.column)));
            self.notes.counted.insert(place);
        }
        let what = match place {
            Place::Header if matches!(self.sheet.columns.get(&cell.column), Some(None)) => {
                format!("column {}", column_letters(cell.column))
            }
            Place::Data(None) if cell.row < self.sheet.rules.header_row() => {
                "the rows above the header".to_owned()
            }
            Place::Data(None) => format!("column {}", column_letters(cell.column)),
            _ => return,
        };
        let place = self.place_name(turn, &what);
        self.notes.unruled.insert(place);
    }

    /// The place with the name that its sheet has in the copy.
    fn place_name(&self, turn: &mut dyn Turn, what: &str) -> String {
        let sheet = self.names.sheet(turn, &self.sheet.name);
        let sheet = sheet.unwrap_or_else(|| self.sheet.name.clone());
        format!("{sheet}, {what}")
    }
}
