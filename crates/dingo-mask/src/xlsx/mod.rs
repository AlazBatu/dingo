//! Workbooks. A name can stand in many places of one: cells, shared strings, formulas and their
//! results, comments, sheet names, defined names, tables, filters, document properties, pivot
//! caches, charts and links. Each part is read, only the places with content are changed, and the
//! rest stays byte for byte. A workbook with a part that is not known here is refused.

mod data;
mod formula;
mod header;
mod package;
mod sheet;
mod xml;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::leak::Numbers;
use crate::number::Style;
use crate::pseudonym::{COLUMN, LINK, NAME, PERSON, SHEET, TABLE, VALUE};
use crate::rules::{header_key, Rule, Rules};
use crate::turn::{Refusal, Turn};
use formula::Names;
use package::{Content, Part};
use sheet::{Cells, Runs, Sheet, Strings};
use xml::{Attr, Edits, Kind, Xml};

/// Things to tell the user about one file.
#[derive(Debug, Default)]
pub(crate) struct Notes {
    /// Where no rule says what the cells are.
    pub unruled: BTreeSet<String>,
    /// Quantities and ratios that a rule multiplies.
    pub counted: BTreeSet<String>,
    /// Formulas with two multiplied numbers in one product.
    pub crossed: BTreeSet<String>,
    /// What the copy does not have.
    pub dropped: BTreeSet<String>,
}

const WORKBOOK: &str = "xl/workbook.xml";
const STRINGS: &str = "xl/sharedStrings.xml";
const CUSTOM: &str = "docProps/custom.xml";

pub(crate) fn turn(
    turn: &mut dyn Turn,
    bytes: &[u8],
    path: &str,
    rules: &Rules,
    notes: &mut Notes,
) -> Result<Vec<u8>, Refusal> {
    let mut parts = package::read(bytes)?;
    if turn.masking() {
        refuse_and_drop(&mut parts, notes)?;
    }
    let changed = Book::read(turn, &parts, path, rules)?.turn(turn, notes)?;
    for (index, text) in changed {
        if let Content::Xml { text: old, .. } = &mut parts[index].content {
            *old = text;
        }
    }
    if turn.masking() {
        for part in &parts {
            if part.text().is_some_and(|text| turn.has_key_in(text)) {
                return Err(crate::folder::holds_key());
            }
        }
    }
    package::write(&parts)
}

fn refuse_and_drop(parts: &mut Vec<Part>, notes: &mut Notes) -> Result<(), Refusal> {
    if let Some(refusal) = parts.iter().find_map(|part| package::refuses(&part.name)) {
        return Err(refusal);
    }
    drop_parts(parts, notes)
}

/// The cells of one sheet, each with its row from 1 and its column from 0.
pub(crate) struct SheetCells {
    pub name: String,
    pub cells: Vec<(u32, u32, String)>,
}

/// Why a workbook is refused only as long as the rules say what they say now.
pub(crate) struct ForNow(pub Refusal);

/// The cells of every sheet of a real workbook. Fails when masking would refuse the workbook
/// whatever the rules say. `turn` hides what `rules` hide, and nothing is written.
pub(crate) fn tables(
    turn: &mut dyn Turn,
    bytes: &[u8],
    path: &str,
    rules: &Rules,
) -> Result<(Vec<SheetCells>, Option<ForNow>), Refusal> {
    let mut parts = package::read(bytes)?;
    refuse_and_drop(&mut parts, &mut Notes::default())?;
    let book = Book::read(turn, &parts, path, rules)?;
    let mut tables = Vec::new();
    for sheet in &book.sheets {
        let xml = find(&parts, &sheet.part).and_then(|index| book.xml.get(&index));
        let cells = xml.map(|xml| sheet::texts(xml, &book.strings));
        tables.push(SheetCells {
            name: sheet.name.clone(),
            cells: cells.transpose()?.unwrap_or_default(),
        });
    }
    match book.turn(turn, &mut Notes::default()) {
        Ok(_) => Ok((tables, None)),
        Err(why) if why == data::hidden_number() => Ok((tables, Some(ForNow(why)))),
        Err(why) => Err(why),
    }
}

/// Shows `turn` every text of a workbook and changes nothing.
pub(crate) fn read(
    turn: &mut dyn Turn,
    bytes: &[u8],
    path: &str,
    rules: &Rules,
) -> Result<(), Refusal> {
    let parts = package::read(bytes)?;
    let book = Book::read(turn, &parts, path, rules)?;
    book.turn(turn, &mut Notes::default()).map(drop)
}

/// Removes parts that only matter for one printer or a preview, and what points to them.
fn drop_parts(parts: &mut Vec<Part>, notes: &mut Notes) -> Result<(), Refusal> {
    if !parts.iter().any(|part| package::is_dropped(&part.name)) {
        return Ok(());
    }
    let mut cuts = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let relations = package::relations(parts, &part.name)?;
        let gone: HashSet<_> = relations
            .iter()
            .filter(|relation| relation.part.as_deref().is_some_and(package::is_dropped))
            .map(|relation| relation.id.as_str())
            .collect();
        if gone.is_empty() {
            continue;
        }
        let list = package::relations_name(&part.name);
        let list = parts.iter().position(|part| part.name == list);
        cuts.push((index, cut(part, "pageSetup", "id", &gone, false)?));
        if let Some(list) = list {
            cuts.push((list, cut(&parts[list], "Relationship", "Id", &gone, true)?));
        }
    }
    // The preview belongs to the package itself, not to a part.
    if let Some(index) = parts.iter().position(|part| part.name == "_rels/.rels") {
        let relations = package::relations(parts, "")?;
        let gone = relations
            .iter()
            .filter(|relation| relation.part.as_deref().is_some_and(package::is_dropped));
        let gone = gone.map(|relation| relation.id.as_str()).collect();
        cuts.push((
            index,
            cut(&parts[index], "Relationship", "Id", &gone, true)?,
        ));
    }
    if let Some(index) = parts
        .iter()
        .position(|part| part.name == "[Content_Types].xml")
    {
        let gone: Vec<_> = parts
            .iter()
            .filter(|part| package::is_dropped(&part.name))
            .collect();
        let gone: Vec<_> = gone.iter().map(|part| format!("/{}", part.name)).collect();
        let gone = gone.iter().map(String::as_str).collect();
        cuts.push((
            index,
            cut(&parts[index], "Override", "PartName", &gone, true)?,
        ));
    }
    for (index, new) in cuts {
        if let (Content::Xml { text, .. }, Some(new)) = (&mut parts[index].content, new) {
            *text = new;
        }
    }
    parts.retain(|part| !package::is_dropped(&part.name));
    notes
        .dropped
        .insert("printer settings or the preview picture".to_owned());
    Ok(())
}

/// Cuts the elements, or only the attribute, where `attr` is one of `values`.
fn cut(
    part: &Part,
    element: &str,
    attr: &str,
    values: &HashSet<&str>,
    whole: bool,
) -> Result<Option<String>, Refusal> {
    let Some(text) = part.text() else {
        return Ok(None);
    };
    let xml = Xml::parse(text)?;
    let mut edits = Edits::default();
    for at in xml.all(element) {
        for found in xml.attrs(at).iter().filter(|found| found.name == attr) {
            if values.contains(&*xml.decoded(&found.value)?) {
                edits.raw(
                    if whole {
                        xml.tokens[at].range.start..xml.tokens[xml.close(at)].range.end
                    } else {
                        xml.whole_attr(found)
                    },
                    "",
                );
            }
        }
    }
    edits.apply(text)
}

pub struct Book<'a, 'r> {
    parts: &'a [Part],
    /// The XML parts, by their index in `parts`.
    xml: BTreeMap<usize, Xml<'a>>,
    sheets: Vec<Sheet<'r>>,
    /// Which sheet a table is in.
    tables: BTreeMap<String, usize>,
    names: Names,
    strings: Strings,
    /// Whether text outside the cells is free text.
    other_text: bool,
}

impl<'a, 'r> Book<'a, 'r> {
    fn read(
        turn: &dyn Turn,
        parts: &'a [Part],
        path: &str,
        rules: &'r Rules,
    ) -> Result<Self, Refusal> {
        let mut xml = BTreeMap::new();
        for (index, part) in parts.iter().enumerate() {
            match part.text().map(Xml::parse) {
                Some(Ok(parsed)) => {
                    let mut kinds = parsed.tokens.iter().map(|token| &token.kind);
                    if turn.masking() && kinds.any(|kind| matches!(kind, Kind::Comment)) {
                        return Err(Refusal::new("a part of it has a comment in its XML"));
                    }
                    xml.insert(index, parsed);
                }
                Some(Err(refusal)) if turn.masking() => return Err(refusal),
                _ => {}
            }
        }
        let part = |name: &str| xml.get(&find(parts, name)?);
        let strings = Strings::read(part(STRINGS))?;
        let mut names = Names::default();
        let mut other_text = false;
        let unknown = || Refusal::new("it is built in an unknown way");
        let workbook = part(WORKBOOK).ok_or_else(unknown)?;
        let relations = package::relations(parts, WORKBOOK)?;
        let mut sheets = Vec::new();
        let mut hidden = HashSet::new();
        for at in workbook.all("sheet") {
            let name = workbook.attr(at, "name")?.ok_or_else(unknown)?.into_owned();
            let ids = workbook.attrs(at).iter();
            let mut ids = ids.filter(|attr| attr.name == "id" && !attr.prefix.is_empty());
            let id = ids.next().map(|attr| &workbook.text[attr.value.clone()]);
            let target = relations
                .iter()
                .find(|relation| Some(relation.id.as_str()) == id);
            let target = target
                .and_then(|target| target.part.clone())
                .ok_or_else(unknown)?;
            names.made(SHEET, &name);
            let real = turn.real(&name);
            let mut table = rules.table(path, Some(&real));
            if table.names_sheet(&real) {
                names.shown_sheets.insert(name.clone());
            }
            other_text |= table.other_text();
            let mut columns = BTreeMap::new();
            if let Some(xml) = part(&target) {
                let headers = sheet::headers(xml, &strings, table.header_row())?;
                let real = headers.values().filter(|(_, is_listed)| *is_listed);
                let real: Vec<_> = real.map(|(header, _)| turn.real(header)).collect();
                table = table.with_header(&real);
                if !table.is_open() {
                    let cells = sheet::texts(xml, &strings)?.into_iter();
                    hidden.extend(cells.map(|(_, _, text)| header_key(&text)));
                }
                for (column, (header, _)) in headers {
                    let rule = table.rule(&turn.real(&header));
                    if rule.is_some() {
                        names.ruled_columns.insert(header_key(&header));
                    }
                    if rule == Some(&Rule::Multiply) {
                        let sheet = header_key(&name);
                        names.multiplied.insert((sheet, column));
                        names.multiplied_headers.insert(header_key(&header));
                    }
                    columns.insert(column, rule);
                }
            }
            sheets.push(Sheet {
                name,
                part: target,
                rules: table,
                columns,
            });
        }
        // Tables and pivot tables of a hidden sheet repeat its cells.
        names.ruled_columns.retain(|name| !hidden.contains(name));
        // Cells are only turned with their sheet, so none may be left over.
        let listed = |part: &Part| {
            sheets
                .iter()
                .any(|sheet: &Sheet<'_>| sheet.part == part.name)
        };
        let is_lost = |part: &Part| is_sheet(&part.name) && !listed(part);
        let is_missing = |sheet: &Sheet<'_>| !is_sheet(&sheet.part) || part(&sheet.part).is_none();
        if turn.masking() && (parts.iter().any(is_lost) || sheets.iter().any(is_missing)) {
            return Err(Refusal::new(
                "it has a sheet that is not in its list of sheets",
            ));
        }
        for at in workbook.all("definedName") {
            let name = workbook.attr(at, "name")?.unwrap_or_default();
            names.made(NAME, &name);
            names.defined.insert(header_key(&name));
        }
        let mut tables = BTreeMap::new();
        for (index, sheet) in sheets.iter().enumerate() {
            for relation in package::relations(parts, &sheet.part)? {
                let Some(xml) = relation.part.and_then(|name| part(&name)) else {
                    continue;
                };
                for at in xml.all("table") {
                    for attr in ["name", "displayName"] {
                        let name = xml.attr(at, attr)?.unwrap_or_default();
                        names.made(NAME, &name);
                        let name = header_key(&name);
                        names.defined.insert(name.clone());
                        tables.insert(name, index);
                    }
                }
                for at in xml.all("tableColumn") {
                    names.made(COLUMN, &xml.attr(at, "name")?.unwrap_or_default());
                }
            }
        }
        Ok(Self {
            parts,
            xml,
            sheets,
            tables,
            names,
            strings,
            other_text,
        })
    }

    /// The new text of each part that changes.
    fn turn(
        mut self,
        turn: &mut dyn Turn,
        notes: &mut Notes,
    ) -> Result<Vec<(usize, String)>, Refusal> {
        let mut edits: BTreeMap<usize, Edits> = BTreeMap::new();
        let mut formulas = false;
        for sheet in &self.sheets {
            let Some(index) = find(self.parts, &sheet.part) else {
                continue;
            };
            let Some(xml) = self.xml.get(&index) else {
                continue;
            };
            let mut cells = Cells {
                xml,
                sheet,
                names: &self.names,
                strings: &mut self.strings,
                edits: edits.entry(index).or_default(),
                notes,
            };
            formulas |= cells.turn(turn)?;
        }
        let strings = find(self.parts, STRINGS);
        let read = std::mem::replace(&mut self.strings, Strings::read(None)?);
        if let Some(index) = strings {
            edits.insert(index, read.finish(turn));
        }
        let fields = self.pivot_fields(turn)?;
        for (&index, xml) in &self.xml {
            let name = self.parts[index].name.as_str();
            let edits = edits.entry(index).or_default();
            if Some(index) == strings {
                continue;
            }
            if name.starts_with("xl/charts/chart") {
                self.chart(turn, xml, edits)?;
            } else if let Some(fields) = fields.get(name) {
                data::pivot(turn, xml, fields, edits)?;
            }
            self.others(turn, name, xml, edits)?;
            if name == WORKBOOK && formulas && !turn.masking() {
                recalculate(xml, edits);
            }
        }
        let texts = edits.into_iter().filter_map(|(index, edits)| {
            let text = self.parts[index].text()?;
            edits.apply(text).transpose().map(|text| Ok((index, text?)))
        });
        texts.collect()
    }

    /// Everything that is not a cell, a shared string or a copy of cells.
    fn others(
        &self,
        turn: &mut dyn Turn,
        part: &str,
        xml: &Xml<'_>,
        edits: &mut Edits,
    ) -> Result<(), Refusal> {
        let is_sheet = is_sheet(part);
        let mut parents = Vec::new();
        let mut at = 0;
        while at < xml.tokens.len() {
            let element = xml.name(at);
            if is_sheet && element == "c" {
                at = xml.close(at) + 1;
                continue;
            }
            let attrs = match &xml.tokens[at].kind {
                Kind::Open { attrs, empty } => {
                    if !empty {
                        parents.push(element);
                    }
                    attrs
                }
                Kind::Text => {
                    let parent = parents.last().copied().unwrap_or_default();
                    self.text(turn, part, parent, xml, at, edits)?;
                    at += 1;
                    continue;
                }
                Kind::Close => {
                    parents.pop();
                    at += 1;
                    continue;
                }
                Kind::Comment | Kind::Declaration => {
                    at += 1;
                    continue;
                }
            };
            if turn.masking() && REFUSED.iter().any(|(name, _)| *name == element) {
                let why = REFUSED.iter().find(|(name, _)| *name == element);
                return Err(Refusal::new(why.map_or("", |(_, why)| why)));
            }
            // A pseudonym does not fit into a property that is a number.
            if turn.masking() && part == CUSTOM && CUSTOM_NUMBERS.contains(&element) {
                return Err(Refusal::new(
                    "a document property in it is a number or a date",
                ));
            }
            for attr in attrs {
                let value = xml.decoded(&attr.value)?;
                let what = match listed(element, &attr.name) {
                    Some(What::Outside) if !leads_out(xml, at, &value)? => None,
                    Some(What::Style) if xml.attr(at, "builtinId")?.is_some() => None,
                    Some(what) => Some(what),
                    None if is_fixed(attr) => None,
                    None if attr.name == "typeface" => Some(What::Known),
                    None if NAMING.contains(&attr.name.as_str())
                        && !NAMED_BY_FORMAT.contains(&element) =>
                    {
                        Some(What::Unknown)
                    }
                    None if part.starts_with("xl/pivotCache/")
                        && data::is_copy(element, &attr.name) =>
                    {
                        None
                    }
                    // The formats themselves use no such letters, so somebody wrote this.
                    None if !turn.masking() || has_accents(&value) => Some(What::Unknown),
                    None => None,
                };
                let Some(what) = what else { continue };
                if let Some(new) = self.other(turn, what, &value)? {
                    edits.attr(xml, attr, &new);
                }
            }
            // One text can be in several pieces, and a name can go from one into the next.
            let whole = matches!(element, "text" | "p") && (self.other_text || !turn.masking());
            if whole && xml.below(at, "t").next().is_some() {
                let runs = Runs::below(xml, at)?;
                if let Some(new) = turn.free(&runs.text) {
                    runs.set(turn, edits, &new);
                }
                parents.pop();
                at = xml.close(at) + 1;
                continue;
            }
            at += 1;
        }
        Ok(())
    }

    /// The text at `at`, which stands in the element `parent`.
    fn text(
        &self,
        turn: &mut dyn Turn,
        part: &str,
        parent: &str,
        xml: &Xml<'_>,
        at: usize,
        edits: &mut Edits,
    ) -> Result<(), Refusal> {
        let range = xml.tokens[at].range.clone();
        let text = xml.decoded(&range)?;
        // The copies of cells in charts are turned with the chart.
        if text.trim().is_empty() || part.starts_with("xl/charts/chart") && parent == "v" {
            return Ok(());
        }
        let what = match document_text(part) {
            Some(shown) if shown.contains(&parent) => return Ok(()),
            Some(_) => self.document_place(part, parent, &text),
            None if part.ends_with(".vml") && VML_TEXT.contains(&parent) => What::Text,
            None => match listed_text(parent) {
                Some(what) => what,
                None if turn.masking() && !has_words(&text) => return Ok(()),
                None => What::Unknown,
            },
        };
        if let Some(new) = self.other(turn, what, &text)? {
            edits.text(range, &new);
        }
        Ok(())
    }

    fn document_place(&self, part: &str, element: &str, text: &str) -> What {
        if part.ends_with("core.xml") && matches!(element, "creator" | "lastModifiedBy") {
            return What::Person;
        }
        if part.ends_with("app.xml") && element == "lpstr" {
            if self.sheets.iter().any(|sheet| sheet.name == text) {
                return What::Sheet;
            }
            if text.contains('!') {
                return What::Formula;
            }
        }
        What::Text
    }

    fn other(
        &self,
        turn: &mut dyn Turn,
        what: What,
        text: &str,
    ) -> Result<Option<String>, Refusal> {
        Ok(match what {
            What::Formula => self.names.formula(turn, None, text)?,
            What::List => match text
                .strip_prefix('"')
                .and_then(|text| text.strip_suffix('"'))
            {
                Some(list) if turn.masking() && !list.contains('"') => {
                    let items = list.split(',').map(|item| {
                        let hidden = turn.whole(VALUE, item);
                        hidden.unwrap_or_else(|| item.to_owned())
                    });
                    Some(format!("\"{}\"", items.collect::<Vec<_>>().join(",")))
                }
                _ => self.names.formula(turn, None, text)?,
            },
            What::Sheet => self.names.sheet(turn, text),
            What::Name => self.names.name(turn, NAME, text),
            What::Table => self.names.name(turn, TABLE, text),
            What::Column => self.names.column(turn, text),
            What::Person => turn.whole(PERSON, text),
            What::Outside => turn.whole(LINK, text),
            What::Format if turn.masking() => hide_in_format(turn, text),
            What::Piece if turn.masking() && !self.other_text => turn.whole(VALUE, text),
            What::Text | What::Unknown if turn.masking() && formula::is_generic(text) => None,
            What::Unknown if turn.masking() => turn.whole(VALUE, text),
            What::Text | What::Header if turn.masking() && !self.other_text => {
                turn.whole(VALUE, text)
            }
            What::Header => {
                let mut new = String::new();
                for (is_text, piece) in header::pieces(text) {
                    let turned = if is_text { turn.free(piece) } else { None };
                    new.push_str(turned.as_deref().unwrap_or(piece));
                }
                (new != text).then_some(new)
            }
            What::Style if turn.masking() => turn.whole(VALUE, text),
            What::Known => turn.font(text),
            What::Piece | What::Text | What::Style | What::Format | What::Unknown => {
                turn.free(text)
            }
        })
    }
}

fn is_sheet(part: &str) -> bool {
    part.starts_with("xl/worksheets/sheet")
}

fn find(parts: &[Part], name: &str) -> Option<usize> {
    parts.iter().position(|part| part.name == name)
}

/// What a place outside the cells holds.
#[derive(Clone, Copy, PartialEq)]
enum What {
    Formula,
    /// The choices of a cell: a formula, or `"Ayşe Yılmaz,Can Öz"`.
    List,
    Sheet,
    Name,
    Table,
    Column,
    Person,
    /// The target of a link that leads out of the workbook.
    Outside,
    /// The code of a number format, which can have text in quotes.
    Format,
    /// The name of a cell style that the user made.
    Style,
    Text,
    /// The text at the top or the bottom of a printed page, with codes such as `&L`.
    Header,
    /// A piece of a text. Its neighbors touch it, so it is hidden whatever it says: a pseudonym
    /// after a word is not found again.
    Piece,
    /// A place that is in no list.
    Unknown,
    /// The name of a font. Other fonts have to keep theirs, so only known values are hidden.
    Known,
}

/// Whether somebody could have written this text: the formats write numbers, True and False.
fn has_words(text: &str) -> bool {
    text.contains(char::is_alphabetic)
        && !["true", "false", "general"].contains(&text.trim().to_ascii_lowercase().as_str())
}

fn has_accents(text: &str) -> bool {
    text.chars().any(|c| !c.is_ascii() && c.is_alphabetic())
}

/// Attributes with words of the formats themselves, such as addresses of schemas and names of
/// features.
fn is_fixed(attr: &Attr) -> bool {
    let names = [
        "Type",
        "ContentType",
        "Ignorable",
        "Requires",
        "uri",
        "xmlns",
    ];
    attr.prefix == "xmlns" || names.contains(&attr.name.as_str())
}

fn leads_out(xml: &Xml<'_>, at: usize, target: &str) -> Result<bool, Refusal> {
    let outside = xml.attr(at, "TargetMode")?.as_deref() == Some("External");
    Ok(outside || target.starts_with('#') || target.contains(':'))
}

/// Attributes with content, by element. Several names are separated by spaces.
const ATTRS: &[(&str, &str, What)] = &[
    ("name", "val", What::Known),
    ("rFont", "val", What::Known),
    ("slicerStyles", "defaultSlicerStyle", What::Unknown),
    ("timelineStyles", "defaultTimelineStyle", What::Unknown),
    (
        "tableStyles",
        "defaultTableStyle defaultPivotStyle",
        What::Unknown,
    ),
    ("absPath", "url", What::Text),
    ("cNvPr", "name descr title", What::Text),
    ("cacheField", "name", What::Column),
    ("cacheField", "caption", What::Text),
    ("cellStyle", "name", What::Style),
    ("cfRule", "text", What::Text),
    ("cfvo", "val", What::Formula),
    ("customFilter", "val", What::Text),
    ("customWorkbookView", "name", What::Text),
    ("dataField", "name", What::Text),
    (
        "dataValidation",
        "error errorTitle prompt promptTitle",
        What::Text,
    ),
    ("definedName", "name", What::Name),
    (
        "definedName",
        "comment customMenu description help statusBar",
        What::Text,
    ),
    ("fileSharing", "userName", What::Person),
    (
        "filter",
        "val name description stringValue1 stringValue2",
        What::Text,
    ),
    ("hlinkClick", "tooltip", What::Text),
    ("hlinkHover", "tooltip", What::Text),
    ("hyperlink", "display tooltip", What::Text),
    ("hyperlink", "location", What::Formula),
    ("item", "n", What::Text),
    ("numFmt", "formatCode", What::Format),
    ("sortCondition", "customList", What::Text),
    ("pageField", "name cap", What::Text),
    ("person", "displayName", What::Person),
    ("person", "userId", What::Text),
    ("pivotCacheDefinition", "refreshedBy", What::Person),
    ("pivotField", "name subtotalCaption", What::Text),
    (
        "pivotTableDefinition",
        "name dataCaption grandTotalCaption errorCaption missingCaption rowHeaderCaption \
         colHeaderCaption tag altText altTextSummary",
        What::Text,
    ),
    ("property", "name linkTarget", What::Text),
    ("protectedRange", "name", What::Text),
    ("Relationship", "Target", What::Outside),
    ("shape", "alt title", What::Text),
    ("sheet", "name", What::Sheet),
    ("sheetPr", "codeName", What::Name),
    ("sp", "textlink", What::Formula),
    ("table", "comment altText altTextSummary", What::Text),
    ("table", "name displayName", What::Table),
    ("tableColumn", "name", What::Column),
    ("tableColumn", "totalsRowLabel uniqueName", What::Text),
    ("workbookPr", "codeName", What::Name),
    ("worksheetSource", "name", What::Table),
    ("worksheetSource", "sheet", What::Sheet),
];

/// Attributes that hold a name or a note in whatever element they stand.
const NAMING: [&str; 18] = [
    "alt",
    "altText",
    "altTextSummary",
    "author",
    "caption",
    "comment",
    "descr",
    "description",
    "displayName",
    "label",
    "macro",
    "name",
    "tag",
    "title",
    "tooltip",
    "url",
    "user",
    "userName",
];

/// Elements whose `name` is a word of the format: points of shapes and kinds of metadata.
const NAMED_BY_FORMAT: [&str; 4] = ["gd", "metadataType", "futureMetadata", "feature"];

/// Elements with content.
const TEXTS: &[(&str, What)] = &[
    ("author", What::Person),
    ("calculatedColumnFormula", What::Formula),
    ("definedName", What::Formula),
    ("evenFooter", What::Header),
    ("evenHeader", What::Header),
    ("f", What::Formula),
    ("firstFooter", What::Header),
    ("firstHeader", What::Header),
    ("formatCode", What::Format),
    ("formula", What::Formula),
    ("formula1", What::List),
    ("formula2", What::Formula),
    ("name", What::Text),
    ("oddFooter", What::Header),
    ("oddHeader", What::Header),
    ("sqref", What::Formula),
    ("t", What::Piece),
    ("text", What::Text),
    ("totalsRowFormula", What::Formula),
];

/// Elements of old drawings that hold what the user wrote. The others hold numbers.
const VML_TEXT: [&str; 8] = ["div", "font", "span", "b", "i", "u", "p", "textbox"];

/// Elements that keep values in ways that are not turned.
const REFUSED: [(&str, &str); 7] = [
    ("scenarios", "it has scenarios, which keep values of cells"),
    (
        "top10",
        "it has a top-ten filter, which keeps a value of a cell",
    ),
    (
        "dynamicFilter",
        "it has a filter that keeps values of cells",
    ),
    (
        "calculatedItems",
        "a pivot table in it has calculated items",
    ),
    ("consolidation", "a pivot table in it joins several ranges"),
    ("externalData", "a chart in it has a table of its own"),
    (
        "webPublishItems",
        "it has settings for publishing on the web",
    ),
];

const CUSTOM_NUMBERS: [&str; 15] = [
    "i1", "i2", "i4", "i8", "int", "ui1", "ui2", "ui4", "ui8", "uint", "r4", "r8", "decimal", "cy",
    "date",
];

/// The elements of document properties that tell nothing about people or content. All others are
/// hidden.
fn document_text(part: &str) -> Option<&'static [&'static str]> {
    Some(match part {
        "docProps/core.xml" => &[
            "created",
            "modified",
            "lastPrinted",
            "revision",
            "version",
            "language",
        ],
        "docProps/app.xml" => &[
            "Application",
            "AppVersion",
            "DocSecurity",
            "ScaleCrop",
            "LinksUpToDate",
            "SharedDoc",
            "HyperlinksChanged",
            "TotalTime",
            "i4",
        ],
        CUSTOM => &["bool", "filetime"],
        _ => return None,
    })
}

/// Hides words in quotes. Units such as `"TL"` stay.
fn hide_in_format(turn: &mut dyn Turn, code: &str) -> Option<String> {
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""([^"]*)""#).expect("the pattern is constant"));
    let mut hidden = String::new();
    let mut end = 0;
    for quoted in QUOTED.captures_iter(code).filter_map(|found| found.get(1)) {
        if quoted
            .as_str()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .count()
            <= 4
        {
            continue;
        }
        if let Some(new) = turn.whole(VALUE, quoted.as_str()) {
            hidden.push_str(&code[end..quoted.start()]);
            hidden.push_str(&new);
            end = quoted.end();
        }
    }
    (end > 0).then(|| hidden + &code[end..])
}

/// Makes the program that opens the file work out its formulas: an agent's tools leave results
/// that belong to pseudonyms.
fn recalculate(workbook: &Xml<'_>, edits: &mut Edits) {
    if let Some(at) = workbook.all("calcPr").next() {
        let attrs = workbook.attrs(at);
        if let Some(attr) = attrs.iter().find(|attr| attr.name == "fullCalcOnLoad") {
            edits.attr(workbook, attr, "1");
        } else {
            let name = workbook.tokens[at].name.end;
            edits.raw(name..name, " fullCalcOnLoad=\"1\"");
        }
    } else if let Some(at) = workbook
        .all("definedNames")
        .chain(workbook.all("sheets"))
        .next()
    {
        let end = workbook.tokens[workbook.close(at)].range.end;
        let prefix = workbook.prefix(at);
        edits.raw(end..end, format!("<{prefix}calcPr fullCalcOnLoad=\"1\"/>"));
    }
}

/// One text of a finished workbook, for the last check.
pub(crate) struct Place {
    pub part: String,
    pub text: String,
    pub numbers: Numbers,
    /// It looks like a color or an identifier, which has the letters of short names by chance.
    pub is_id: bool,
    /// Whether a user wrote it, so that places with a short value are worth a look.
    pub counts: bool,
}

/// Every text and every attribute of a finished workbook, also where nothing was turned.
pub(crate) fn places(bytes: &[u8]) -> Result<Vec<Place>, Refusal> {
    let mut places = Vec::new();
    for part in package::read(bytes)? {
        let Some(text) = part.text() else {
            return Err(Refusal::new("it has a part that dingo-mask does not know"));
        };
        let xml = Xml::parse(text)?;
        let mut add = |text: &str, numbers: Numbers, counts: bool| {
            if text.contains(char::is_alphanumeric) && !formula::is_generic(text) {
                let is_number = crate::number::is_number(text.trim(), Style::Xml);
                places.push(Place {
                    part: part.name.clone(),
                    text: text.to_owned(),
                    numbers: match numbers {
                        // The rule of the cell left it or changed it.
                        Numbers::All if is_number => Numbers::None,
                        numbers => numbers,
                    },
                    is_id: numbers == Numbers::Long && is_id(text),
                    counts,
                });
            }
        };
        let mut parents = Vec::new();
        // The end of the text with several pieces that is read now. It is counted as a whole.
        let mut whole = 0;
        for (at, token) in xml.tokens.iter().enumerate() {
            let element = xml.name(at);
            match &token.kind {
                Kind::Open { attrs, empty } => {
                    if !empty {
                        parents.push(element);
                    }
                    for attr in attrs.iter().filter(|attr| !is_fixed(attr)) {
                        let value = xml.decoded(&attr.value)?;
                        match listed(element, &attr.name) {
                            Some(What::Formula) => {
                                add(&formula::without_places(&value), Numbers::None, true);
                            }
                            Some(_) => add(&value, Numbers::All, true),
                            None if NAMING.contains(&attr.name.as_str()) => {
                                add(&value, Numbers::All, true);
                            }
                            None if PLACES.contains(&attr.name.as_str()) => {
                                add(&formula::without_places(&value), Numbers::None, false);
                            }
                            None => add(&value, Numbers::Long, false),
                        }
                    }
                    if at >= whole && matches!(element, "si" | "is" | "p" | "text") {
                        let runs = Runs::below(&xml, at)?;
                        if !runs.text.is_empty() {
                            whole = xml.close(at);
                            add(&runs.text, Numbers::All, true);
                        }
                    }
                }
                Kind::Close => drop(parents.pop()),
                Kind::Text => {
                    let text = xml.decoded(&token.range)?;
                    let parent = parents.last().copied().unwrap_or_default();
                    let is_formula =
                        matches!(listed_text(parent), Some(What::Formula | What::List));
                    let own = document_text(&part.name).is_some_and(|own| own.contains(&parent));
                    // It says "Microsoft Excel", also when Microsoft is a customer.
                    if parent == "Application" {
                        continue;
                    }
                    let is_header = listed_text(parent) == Some(What::Header);
                    if is_header {
                        // Without the codes, because a name can go on after one.
                        let pieces = header::pieces(&text);
                        let texts = pieces.iter().filter(|(is_text, _)| *is_text);
                        let words: String = texts.map(|(_, piece)| *piece).collect();
                        add(&words, Numbers::All, true);
                    } else if is_formula {
                        add(&formula::without_places(&text), Numbers::None, true);
                    } else {
                        let numbers = if own { Numbers::None } else { Numbers::All };
                        add(&text, numbers, !own && at >= whole);
                    }
                }
                Kind::Comment | Kind::Declaration => {}
            }
        }
    }
    Ok(places)
}

fn listed_text(element: &str) -> Option<What> {
    let mut listed = TEXTS.iter();
    listed
        .find(|(name, _)| *name == element)
        .map(|(_, what)| *what)
}

fn listed(element: &str, attr: &str) -> Option<What> {
    let mut listed = ATTRS.iter();
    let fits = |(name, attrs, _): &&(&str, &str, What)| {
        *name == element && attrs.split(' ').any(|name| name == attr)
    };
    listed.find(fits).map(|(_, _, what)| *what)
}

/// Attributes that point to cells: the letters of a column can be a name.
const PLACES: [&str; 5] = ["r", "ref", "sqref", "activeCell", "topLeftCell"];

/// A color or an identifier such as `{00ECE0AA-1ADA-4000-9ECE-0123456789AB}`.
fn is_id(text: &str) -> bool {
    let digits = text.trim_matches(['{', '}']);
    let hex = |c: char| c.is_ascii_hexdigit() || c == '-';
    matches!(digits.len(), 6 | 8 | 32 | 36)
        && digits.chars().all(hex)
        && digits.contains(|c: char| c.is_ascii_digit())
}
