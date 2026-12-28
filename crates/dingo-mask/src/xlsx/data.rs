//! Charts and pivot tables keep a copy of the cells they show.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use regex::Regex;

use super::sheet::{cell_place, Place, Sheet};
use super::xml::{Edits, Xml};
use super::{find, package, Book};
use crate::number::{is_number, Style};
use crate::pseudonym::VALUE;
use crate::rules::{header_key, Rule};
use crate::turn::{Cell, Refusal, Turn, Turned};

/// The cells that a chart shows, such as `'Satış 1'!$C$2:$C$9`.
struct Area<'a, 'r> {
    sheet: &'a Sheet<'r>,
    first: (u32, u32),
    last: (u32, u32),
}

impl<'r> Area<'_, 'r> {
    fn place(&self, index: u32) -> Option<(Place<'r>, u32)> {
        let (row, column) = self.first;
        let (row, column) = if column == self.last.1 {
            (row.checked_add(index)?, column)
        } else if row == self.last.0 {
            (row, column.checked_add(index)?)
        } else {
            return None;
        };
        Some((self.sheet.place(row, column), column))
    }
}

impl<'a, 'r> Book<'a, 'r> {
    fn area(&self, reference: &str) -> Option<Area<'_, 'r>> {
        static AREA: LazyLock<Regex> = LazyLock::new(|| {
            let cell = r"\$?[A-Za-z]{1,3}\$?[0-9]{1,7}";
            Regex::new(&format!(
                r"^(?:'((?:[^']|'')+)'|([^'!]+))!({cell})(?::({cell}))?$"
            ))
            .expect("the pattern is constant")
        });
        let found = AREA.captures(reference.trim())?;
        let name = found.get(1).or(found.get(2))?.as_str().replace("''", "'");
        let first = cell_place(&found[3])?;
        Some(Area {
            sheet: self.sheets.iter().find(|sheet| sheet.name == name)?,
            first,
            last: found
                .get(4)
                .map_or(Some(first), |last| cell_place(last.as_str()))?,
        })
    }

    /// Turns the copies of cells in a chart like the cells. A value without a known cell is
    /// treated like a column without a rule.
    pub(super) fn chart(
        &self,
        turn: &mut dyn Turn,
        xml: &Xml<'_>,
        edits: &mut Edits,
    ) -> Result<(), Refusal> {
        let mut places = HashMap::new();
        for name in ["strRef", "numRef"] {
            for reference in xml.all(name) {
                let formula = xml.below(reference, "f").next();
                let formula = formula.map(|at| xml.inner_text(at)).transpose()?;
                let area = formula.and_then(|formula| self.area(&formula));
                for point in xml.below(reference, "pt") {
                    let index = xml.attr(point, "idx")?.and_then(|index| index.parse().ok());
                    let place = area.as_ref().zip(index);
                    let place = place.and_then(|(area, index)| area.place(index));
                    if let (Some(value), Some(place)) = (xml.below(point, "v").next(), place) {
                        let sheet = area.as_ref().map(|area| area.sheet);
                        places.insert(value, (sheet, place));
                    }
                }
            }
        }
        for at in xml.all("v") {
            let Some(range) = xml.inner(at)? else {
                continue;
            };
            let text = xml.decoded(&range)?;
            let cell = if is_number(&text, Style::Xml) {
                Cell::Number(&text)
            } else {
                Cell::Marked(&text)
            };
            let new = match places.get(&at) {
                Some((Some(sheet), (Place::Header, column))) => {
                    self.names.header(turn, sheet, *column, cell)
                }
                Some((_, (Place::Data(rule), _))) => turn.cell(*rule, cell),
                _ => turn.cell(None, cell),
            };
            if let Some(new) = new {
                edits.text(range, &new.into_string());
            }
        }
        Ok(())
    }

    /// The rules of the fields of each pivot cache, by the name of the part.
    pub(super) fn pivot_fields(
        &self,
        turn: &dyn Turn,
    ) -> Result<BTreeMap<String, Vec<Option<&'r Rule>>>, Refusal> {
        let mut found = BTreeMap::new();
        for (index, xml) in &self.xml {
            let name = &self.parts[*index].name;
            if !name.starts_with("xl/pivotCache/pivotCacheDefinition") {
                continue;
            }
            let mut sheet = None;
            for source in xml.all("worksheetSource") {
                if let Some(name) = xml.attr(source, "sheet")? {
                    sheet = self.sheets.iter().find(|sheet| sheet.name == name);
                } else if let Some(name) = xml.attr(source, "name")? {
                    let table = self.tables.get(&header_key(&name));
                    sheet = table.map(|index| &self.sheets[*index]);
                }
            }
            let mut fields = Vec::new();
            for field in xml.all("cacheField") {
                if turn.masking() && xml.attr(field, "formula")?.is_some() {
                    return Err(Refusal::new("a pivot table in it has a calculated field"));
                }
                let name = turn.real(&xml.attr(field, "name")?.unwrap_or_default());
                fields.push(sheet.and_then(|sheet| sheet.rules.rule(&name)));
            }
            for relation in package::relations(self.parts, name)? {
                if let Some(records) = relation
                    .part
                    .filter(|part| find(self.parts, part).is_some())
                {
                    found.insert(records, fields.clone());
                }
            }
            found.insert(name.clone(), fields);
        }
        let records = |part: &str| part.starts_with("xl/pivotCache/pivotCacheRecords");
        let lost = self
            .parts
            .iter()
            .any(|part| records(&part.name) && !found.contains_key(&part.name));
        if turn.masking() && lost {
            return Err(Refusal::new(
                "it has data of a pivot table that is not there",
            ));
        }
        Ok(found)
    }
}

/// Whether [`pivot`] turns this attribute.
pub(super) fn is_copy(element: &str, attr: &str) -> bool {
    match element {
        "s" | "n" | "d" => matches!(attr, "v" | "c"),
        "sharedItems" => matches!(attr, "minValue" | "maxValue" | "minDate" | "maxDate"),
        _ => false,
    }
}

/// Turns the copy of the cells in a pivot cache: the list of values in its definition, or its
/// records.
pub(super) fn pivot(
    turn: &mut dyn Turn,
    xml: &Xml<'_>,
    fields: &[Option<&Rule>],
    edits: &mut Edits,
) -> Result<(), Refusal> {
    for (index, field) in xml.all("cacheField").enumerate() {
        let rule = fields.get(index).copied().flatten();
        let end = xml.close(field);
        let shown = matches!(rule, Some(Rule::Keep | Rule::Text));
        for at in field + 1..end {
            if turn.masking() && !shown && xml.is_open(at, "fieldGroup") {
                return Err(hidden_number());
            }
            if xml.is_open(at, "sharedItems") {
                for attr in xml.attrs(at) {
                    match attr.name.as_str() {
                        "minValue" | "maxValue" => value(turn, xml, "n", attr, rule, edits)?,
                        "minDate" | "maxDate" => value(turn, xml, "d", attr, rule, edits)?,
                        _ => {}
                    }
                }
            }
            item(turn, xml, at, rule, edits)?;
        }
    }
    for record in xml.all("r") {
        let mut field = 0;
        let mut at = record + 1;
        let end = xml.close(record);
        while at < end {
            if matches!(xml.name(at), "s" | "n" | "d" | "b" | "e" | "m" | "x") {
                item(turn, xml, at, fields.get(field).copied().flatten(), edits)?;
                field += 1;
            }
            at = xml.close(at) + 1;
        }
    }
    Ok(())
}

fn item(
    turn: &mut dyn Turn,
    xml: &Xml<'_>,
    at: usize,
    rule: Option<&Rule>,
    edits: &mut Edits,
) -> Result<(), Refusal> {
    let kind = xml.name(at);
    if !matches!(kind, "s" | "n" | "d") {
        return Ok(());
    }
    for attr in xml.attrs(at) {
        match attr.name.as_str() {
            "v" => value(turn, xml, kind, attr, rule, edits)?,
            "c" => {
                if let Some(new) = turn.whole(VALUE, &xml.decoded(&attr.value)?) {
                    edits.attr(xml, attr, &new);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn hidden_number() -> Refusal {
    Refusal::new(
        "a pivot table in it keeps numbers or dates of a column that is hidden; give the column \
         the rule keep or multiply, or remove the pivot table",
    )
}

fn value(
    turn: &mut dyn Turn,
    xml: &Xml<'_>,
    kind: &str,
    attr: &super::xml::Attr,
    rule: Option<&Rule>,
    edits: &mut Edits,
) -> Result<(), Refusal> {
    let text = xml.decoded(&attr.value)?;
    let new = match kind {
        "s" => turn.cell(rule, Cell::Text(&text)).map(Turned::into_string),
        "n" => match turn.cell(rule, Cell::Number(&text)) {
            // A pseudonym is no number, and here only a number fits.
            Some(Turned::Text(_)) if turn.masking() => return Err(hidden_number()),
            new => new.map(Turned::into_string),
        },
        _ if turn.masking() && !matches!(rule, Some(Rule::Keep | Rule::Text)) => {
            return Err(hidden_number());
        }
        _ => None,
    };
    if let Some(new) = new {
        edits.attr(xml, attr, &new);
    }
    Ok(())
}
