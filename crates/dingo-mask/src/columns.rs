//! The question "What do your columns hold?" about a real folder: which columns there are, what
//! they look like, and what the user says about them.
//!
//! [`read`] lists the columns, the user confirms with [`confirm`] which rows are headers and decides
//! what the columns hold, [`answer`] puts that into the [`Rules`], and [`Rules::write`] keeps them for
//! the next time. Nothing here changes the folder.
//!
//! # The row with the names
//!
//! An answer shows a heading to the agent. In a table without a header the first row has data, and no
//! look at its words can tell: `Toni Kalan` can be a heading or somebody. So a header row counts only
//! when the user has seen and confirmed it. Until then nothing in the table can be answered, and
//! masking hides the table as a whole. The rules keep what was confirmed, and when other headings
//! stand in the row later, the table is not confirmed any more. A table without a header stays so.
//!
//! [`read`] says which row it takes for the header, so that a screen can show it. It is the row that
//! the rules name. Without one it is the first of the first 20 rows in which more than half of the
//! columns have something, counted by the fullest of these rows. So a title and empty rows above the
//! header are passed over. When the user points to another row, call [`Rules::set_header_row`] and
//! [`read`] again.
//!
//! # Real names
//!
//! A [`Columns`] holds names of files, headings and examples. It is for the eyes of the user: do not
//! log it, and do not give it to an agent. Its `Debug` output and the errors here have none of it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::folder::{read_real, Content};
use crate::number::{is_number, Style};
use crate::rules::{header_key, Changes, Rule, Rules};
use crate::turn::{column_letters, Cell, Refusal, Turn, Turned};
use crate::xlsx::{self, ForNow};
use crate::{alias, csv, detect, fold, product, suspects, Error, Result};

pub use crate::rules::{Holds, Place};

/// How many rows are looked at for the header.
const HEADER_ROWS: u32 = 20;
/// How many examples a column has.
const EXAMPLES: usize = 3;
/// How many letters of an example are shown.
const EXAMPLE_LETTERS: usize = 80;
/// Cells of a column in each table that are looked at for names. The others are only asked whether
/// they are a number, a date or an ordinary word.
const SAMPLE: usize = 200;

/// What a folder holds.
#[derive(Clone, Serialize)]
pub struct Columns {
    /// Every heading once, in the order of the files. Capitals and spaces do not make another one.
    pub columns: Vec<Column>,
    /// Every csv file and every sheet with something in it.
    pub tables: Vec<Table>,
    /// Files that masking will not copy. It finds out more: that a file holds the key of the vault,
    /// or that a known name stayed in the finished copy. See [`Report`](crate::Report).
    pub refused: Vec<Refused>,
    /// Files that are never copied, such as hidden ones and links.
    pub left_out: Vec<String>,
}

#[derive(Clone, Serialize)]
pub struct Column {
    /// The heading as its first table writes it.
    pub name: String,
    pub places: Vec<ColumnPlace>,
    /// Up to three different values, cut after 80 letters. A workbook keeps a date as a number.
    pub examples: Vec<String>,
    pub guess: Guess,
}

/// One table that has the column.
#[derive(Clone, Serialize)]
pub struct ColumnPlace {
    pub place: Place,
    /// What the rules say about it already. Nothing as long as the table is not confirmed.
    pub answer: Option<Holds>,
    /// Whether the header row of the table is confirmed. Otherwise the name can be a value.
    pub confirmed: bool,
}

#[derive(Clone, Serialize)]
pub struct Table {
    pub place: Place,
    /// The row with the names of the columns, counted from 1. It is a guess until it is confirmed.
    pub header_row: u32,
    /// Not for others to change, so that nobody confirms what [`read`] did not say.
    headings: Vec<String>,
    /// Whether the user confirmed that these headings stand in this row. See [`confirm`].
    pub confirmed: bool,
    /// Whether a csv file writes its numbers as `1.234,50`.
    pub decimal_comma: bool,
    /// Columns with values but without a name, as `C`. No answer can name them, so they are hidden.
    pub nameless: Vec<String>,
}

/// What a column looks like, as advice for the user. When nothing is sure it is [`Guess::Unsure`], and
/// that means hidden. A column that [cannot be answered](Column::can_be_answered) has a guess too, but
/// [`answer`] does not take it before the table is confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Guess {
    Person,
    Company,
    /// Amounts, prices and salaries. What happens to them is a choice of the user.
    Money,
    /// Quantities, dates and words such as `Kapalı`, which tell nothing about anybody.
    Open,
    /// Numbers and addresses that belong to somebody, such as a phone number or a customer number.
    Hide,
    /// It can be anything, so it is to be hidden until the user says more.
    Unsure,
}

impl Guess {
    pub fn is_sure(self) -> bool {
        self != Self::Unsure
    }

    /// The answer that fits. There is none for money, which is a choice, and none for
    /// [`Guess::Unsure`]: a column is hidden without an answer, and then its heading is too.
    pub fn holds(self) -> Option<Holds> {
        Some(match self {
            Self::Person => Holds::Person,
            Self::Company => Holds::Company,
            Self::Money | Self::Unsure => return None,
            Self::Open => Holds::Keep,
            Self::Hide => Holds::Code,
        })
    }
}

#[derive(Clone, Serialize)]
pub struct Refused {
    pub file: String,
    pub why: String,
    /// Whether an answer can change it: a pivot table in the workbook keeps numbers of a column that
    /// is hidden now. The columns of such a workbook are listed.
    pub for_now: bool,
}

/// What the user says about a column.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// The name as [`Columns`] has it.
    pub column: String,
    /// Only in this table, or in every table, also in those that come later.
    #[serde(default)]
    pub place: Option<Place>,
    pub holds: Holds,
}

impl Columns {
    /// The columns that nobody has said anything about, in at least one of their tables. They are
    /// hidden there, with their heading.
    pub fn unanswered(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|column| !column.is_answered())
    }
}

impl Column {
    pub fn is_answered(&self) -> bool {
        self.places.iter().all(|place| place.answer.is_some())
    }

    /// Whether one of its tables is confirmed. [`answer`] refuses the others.
    pub fn can_be_answered(&self) -> bool {
        self.places.iter().any(|place| place.confirmed)
    }
}

impl Table {
    /// What stands in the header row, for the user to confirm.
    pub fn headings(&self) -> &[String] {
        &self.headings
    }
}

/// Reads the columns of the real `folder`. `rules` are those of the last time, or
/// `Rules::default()`.
pub fn read(folder: &Path, rules: &Rules) -> Result<Columns> {
    let mut found = Found::default();
    let left_out = read_real(folder, &mut |file, content| {
        let read = content.and_then(|content| found.add(&file, content, rules));
        let (why, for_now) = match read {
            Ok(None) => return,
            Ok(Some(ForNow(Refusal(why)))) => (why, true),
            Err(Refusal(why)) => (why, false),
        };
        found.refused.push(Refused { file, why, for_now });
    })?;
    let columns = found.columns.into_iter().map(|(mut column, values)| {
        column.guess = guess(&column.name, &values);
        column.examples = values.examples;
        column
    });
    Ok(Columns {
        columns: columns.collect(),
        tables: found.tables,
        refused: found.refused,
        left_out,
    })
}

/// Keeps in `rules` that the user saw the header rows of these tables of `columns` and that they are
/// headings, all of them or none. Gives the columns as [`read`] does with the new rules.
///
/// `columns` has to come from [`read`] of the same `folder`, which is read again here. When one of the
/// rows is not the same any more, that is an error.
pub fn confirm(
    folder: &Path,
    columns: &Columns,
    places: &[Place],
    rules: &mut Rules,
) -> Result<Columns> {
    let listed = columns.tables.iter().map(|table| (&table.place, table));
    let listed: HashMap<_, _> = listed.collect();
    let mut changes = Changes::default();
    for (place, number) in places.iter().zip(1..) {
        let table = listed.get(place);
        let table = table.ok_or_else(|| wrong(number, "is about a table that is not there"))?;
        let row = (place, table.header_row, table.headings());
        changes.confirmed.push(row);
        if table.decimal_comma && rules.at(place).style() != Style::Comma {
            changes.with_comma.push(place);
        }
    }
    let new = rules.with(&changes)?;
    let now = read(folder, &new)?;
    let confirmed = now.tables.iter().filter(|table| table.confirmed);
    let mut confirmed: HashMap<_, _> = confirmed.map(|table| (&table.place, table)).collect();
    for (place, number) in places.iter().zip(1..) {
        if !confirmed.contains_key(place) {
            let why = "is about a table whose header row is not the one that was shown";
            return Err(wrong(number, why));
        }
    }
    // The rules cannot tell `Kadir.csv` from `Kadır.csv`, and only one of them was shown.
    confirmed.retain(|place, table| {
        !places.contains(place) && !rules.at(place).is_confirmed(&table.headings)
    });
    if !confirmed.is_empty() {
        let why = "a table that nobody asked about has the name of another";
        return Err(Error::Answers(why.to_owned()));
    }
    *rules = new;
    Ok(now)
}

/// Puts `answers` into `rules`, all of them or none, together with the decimal signs of `columns`. An
/// answer replaces what the rules said about the column. One about a single table counts before one
/// about all, and of two about the same the last one counts.
///
/// The agent sees the heading of every column with an answer, also of a hidden one. So an answer
/// about a name that only stands in tables that are not confirmed is wrong. The confirmation has to
/// be in `rules` themselves, because masking has nothing else: `columns` can be older or newer.
pub fn answer(columns: &Columns, answers: &[Answer], rules: &mut Rules) -> Result<()> {
    let is_confirmed = |table: &&Table| rules.at(&table.place).is_confirmed(&table.headings);
    let tables: Vec<_> = columns.tables.iter().filter(is_confirmed).collect();
    let confirmed: HashSet<_> = tables.iter().map(|table| &table.place).collect();
    let listed = columns.columns.iter();
    let listed: HashMap<_, _> = listed.map(|one| (header_key(&one.name), one)).collect();
    let mut last = BTreeMap::new();
    for (answer, number) in answers.iter().zip(1..) {
        let column = listed.get(&header_key(&answer.column));
        let column = column.ok_or_else(|| wrong(number, "is about a column that is not there"))?;
        let is_confirmed = match &answer.place {
            None => {
                let mut places = column.places.iter();
                places.any(|one| confirmed.contains(&one.place))
            }
            Some(place) if column.places.iter().any(|one| one.place == *place) => {
                confirmed.contains(place)
            }
            Some(_) => return Err(wrong(number, "is about a table without this column")),
        };
        if !is_confirmed {
            let why = "is about a table whose header row is not confirmed";
            return Err(wrong(number, why));
        }
        if !answer.holds.is_usable() {
            return Err(wrong(number, "has a label that is not 1 to 12 letters"));
        }
        // The name goes into the rules as the list has it.
        last.insert((&answer.place, &column.name), (number, &answer.holds));
    }
    let mut changes = Changes::default();
    for ((place, name), (_, holds)) in &last {
        let (name, holds) = ((*name).clone(), (*holds).clone());
        match place {
            None => changes.everywhere.push((name, holds)),
            Some(place) => changes.here.push((place, name, holds)),
        }
    }
    for table in tables {
        if table.decimal_comma && rules.at(&table.place).style() != Style::Comma {
            changes.with_comma.push(&table.place);
        }
    }
    let new = rules.with(&changes)?;
    // The rules cannot tell `Kadir.csv` from `Kadır.csv`.
    for ((place, name), (number, holds)) in &last {
        let place = place.as_ref();
        if place.is_some_and(|place| new.holds(place, name).as_ref() != Some(*holds)) {
            return Err(wrong(*number, "is about a file with the name of another"));
        }
    }
    *rules = new;
    Ok(())
}

/// The number says which one it is, because a name must not be in an error.
fn wrong(number: usize, why: &str) -> Error {
    Error::Answers(format!("number {number} {why}"))
}

/// The list while the files are read.
#[derive(Default)]
struct Found {
    columns: Vec<(Column, Values)>,
    by_name: HashMap<String, usize>,
    tables: Vec<Table>,
    refused: Vec<Refused>,
}

/// A cell that is not empty, with its row from 1 and its column from 0.
type Filled = (u32, u32, String);

impl Found {
    fn add(
        &mut self,
        file: &str,
        content: Content,
        rules: &Rules,
    ) -> Result<Option<ForNow>, Refusal> {
        let place = |sheet| Place {
            file: file.to_owned(),
            sheet,
        };
        match content {
            Content::Text => Ok(None),
            Content::Csv(text) => {
                let table = rules.table(file, None);
                let header_row = match table.given_header_row() {
                    Some(row) => row,
                    None => {
                        let rows = csv::rows_without_header(&text, &table, HEADER_ROWS as usize);
                        let rows = rows.or_else(|_| csv::rows(&text, &table, 1))?;
                        find_header(&filled(rows))
                    }
                };
                let cells = filled(csv::rows(&text, &table, header_row)?);
                let decimal_comma = match table.given_style() {
                    Some(style) => style == Style::Comma,
                    None => has_decimal_comma(&cells),
                };
                self.add_table(place(None), header_row, decimal_comma, &cells, rules);
                Ok(None)
            }
            Content::Xlsx(bytes) => {
                let (sheets, refusal) = xlsx::tables(&mut Trial, &bytes, file, rules)?;
                for sheet in sheets {
                    let mut cells = sheet.cells;
                    cells.retain(|(_, _, text)| !text.trim().is_empty());
                    let place = place(Some(sheet.name));
                    let given = rules.at(&place).given_header_row();
                    let header_row = given.unwrap_or_else(|| find_header(&cells));
                    self.add_table(place, header_row, false, &cells, rules);
                }
                Ok(refusal)
            }
        }
    }

    fn add_table(
        &mut self,
        place: Place,
        header_row: u32,
        decimal_comma: bool,
        cells: &[Filled],
        rules: &Rules,
    ) {
        if cells.is_empty() {
            return;
        }
        let header = cells.iter().filter(|(row, ..)| *row == header_row);
        let headings: Vec<_> = header
            .clone()
            .map(|(.., name)| name.trim().to_owned())
            .collect();
        let confirmed = rules.at(&place).is_confirmed(&headings);
        let mut at_column: HashMap<u32, usize> = HashMap::new();
        for (_, column, name) in header {
            let next = self.columns.len();
            let at = *self.by_name.entry(header_key(name)).or_insert(next);
            if at == next {
                let column = Column {
                    name: name.trim().to_owned(),
                    places: Vec::new(),
                    examples: Vec::new(),
                    guess: Guess::Unsure,
                };
                self.columns.push((column, Values::default()));
            }
            at_column.insert(*column, at);
            let (column, values) = &mut self.columns[at];
            // One table can have a heading twice.
            if column.places.last().map(|last| &last.place) != Some(&place) {
                let answer = confirmed.then(|| rules.holds(&place, name)).flatten();
                column.places.push(ColumnPlace {
                    place: place.clone(),
                    answer,
                    confirmed,
                });
                values.sampled = 0;
            }
        }
        let mut nameless = HashSet::new();
        for (_, column, text) in cells.iter().filter(|(row, ..)| *row > header_row) {
            match at_column.get(column) {
                Some(at) => self.columns[*at].1.add(text.trim()),
                None => drop(nameless.insert(*column)),
            }
        }
        let mut nameless: Vec<_> = nameless.into_iter().collect();
        nameless.sort_unstable();
        self.tables.push(Table {
            place,
            header_row,
            headings,
            confirmed,
            decimal_comma,
            nameless: nameless.into_iter().map(column_letters).collect(),
        });
    }
}

fn filled(rows: Vec<Vec<String>>) -> Vec<Filled> {
    let rows = rows.into_iter().zip(1..);
    let cells = rows.flat_map(|(cells, row)| {
        let cells = cells.into_iter().zip(0..);
        cells.map(move |(text, column)| (row, column, text))
    });
    cells
        .filter(|(_, _, text)| !text.trim().is_empty())
        .collect()
}

/// See the start of this file.
fn find_header(cells: &[Filled]) -> u32 {
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for (row, ..) in cells.iter().take_while(|(row, ..)| *row <= HEADER_ROWS) {
        *counts.entry(*row).or_default() += 1;
    }
    let most = counts.values().copied().max().unwrap_or(0);
    let mut rows = counts.into_iter();
    let full = rows.find(|(_, count)| count * 2 > most);
    full.map_or(1, |(row, _)| row)
}

/// Whether more numbers only make sense as `1.234,50` than as `1,234.50`.
fn has_decimal_comma(cells: &[Filled]) -> bool {
    let (mut comma, mut dot) = (0, 0);
    for (_, _, text) in cells {
        let is = |style| is_number(text.trim(), style);
        match (is(Style::Comma), is(Style::Dot)) {
            (true, false) => comma += 1,
            (false, true) => dot += 1,
            _ => {}
        }
    }
    comma > dot
}

/// Goes through a workbook as masking does, to find out whether it can be masked. It hides numbers
/// where a rule would, because a pivot table has no place for a hidden one.
struct Trial;

impl Turn for Trial {
    fn masking(&self) -> bool {
        true
    }

    fn notes(&self) -> bool {
        false
    }

    fn real(&self, name: &str) -> String {
        name.to_owned()
    }

    fn cell(&mut self, rule: Option<&Rule>, cell: Cell<'_>) -> Option<Turned> {
        let is_shown = matches!(rule, Some(Rule::Keep | Rule::Text | Rule::Multiply));
        let is_hidden = matches!(cell, Cell::Number(_)) && !is_shown;
        is_hidden.then(|| Turned::Text(String::new()))
    }

    fn whole(&mut self, _label: &'static str, _text: &str) -> Option<String> {
        None
    }

    fn free(&mut self, _text: &str) -> Option<String> {
        None
    }
}

/// What the cells of a column are. All of them are counted, and names are looked for in some.
#[derive(Default)]
struct Values {
    examples: Vec<String>,
    all: usize,
    numbers: usize,
    /// Numbers with the sign of a currency.
    amounts: usize,
    dates: usize,
    /// Ordinary words and units that are no name.
    plain: usize,
    /// How many cells of the table that is read now were looked at for names.
    sampled: usize,
    names: Names,
}

#[derive(Default)]
struct Names {
    looked_at: usize,
    /// At least one word of it is a name of people.
    with_name: usize,
    /// Two or more words, and all are.
    full: usize,
    companies: usize,
    /// Phone numbers, addresses, identity numbers.
    patterns: usize,
}

impl Values {
    fn add(&mut self, text: &str) {
        if self.examples.len() < EXAMPLES {
            let example = match text.char_indices().nth(EXAMPLE_LETTERS) {
                Some((end, _)) => format!("{}…", &text[..end]),
                None => text.to_owned(),
            };
            if !self.examples.contains(&example) {
                self.examples.push(example);
            }
        }
        self.all += 1;
        if is_any_number(text) {
            self.numbers += 1;
        } else if is_amount(text) {
            self.amounts += 1;
        } else if DATE.is_match(text) {
            self.dates += 1;
        } else if is_plain(text) {
            self.plain += 1;
        }
        if self.sampled < SAMPLE {
            self.sampled += 1;
            self.names.add(text);
        }
    }
}

impl Names {
    fn add(&mut self, text: &str) {
        self.looked_at += 1;
        self.patterns += usize::from(!detect::patterns(text).is_empty());
        if alias::company(text).is_some() {
            self.companies += 1;
        } else {
            let (all, names) = names_in(text);
            self.with_name += usize::from(names > 0 && all <= 5);
            self.full += usize::from((2..=4).contains(&all) && names == all);
        }
    }

    /// Whether `count` is at least `percent` of what was looked at.
    fn is_most(&self, count: usize, percent: usize) -> bool {
        count > 0 && count * 100 >= self.looked_at * percent
    }
}

/// How many words `text` has, and how many of them people have as a name. None when it has a digit.
fn names_in(text: &str) -> (usize, usize) {
    if text.contains(char::is_numeric) {
        return (0, 0);
    }
    let words = fold::words(text);
    let is_name = |word: &&fold::Word| suspects::is_name_in_any_letters(&text[word.range.clone()]);
    (words.len(), words.iter().filter(is_name).count())
}

fn is_any_number(text: &str) -> bool {
    [Style::Xml, Style::Dot, Style::Comma]
        .into_iter()
        .any(|style| is_number(text, style))
}

fn is_amount(text: &str) -> bool {
    const SIGNS: [&str; 9] = ["₺", "$", "€", "£", "TL", "TRY", "USD", "EUR", "GBP"];
    let number = SIGNS.iter().find_map(|sign| {
        let without = text.strip_suffix(sign);
        without.or_else(|| text.strip_prefix(sign))
    });
    number.is_some_and(|number| is_any_number(number.trim()))
}

static DATE: LazyLock<Regex> = LazyLock::new(|| {
    let day = r"(?:\d{4}([./-])\d{1,2}([./-])\d{1,2}|\d{1,2}[./-]\d{1,2}[./-](?:\d{4}|\d{2}))";
    let time = r"(?:[T ]+\d{1,2}:\d{2}(?::\d{2}(?:\.\d+)?)?Z?)?";
    Regex::new(&format!("^{day}{time}$")).expect("the pattern is constant")
});

/// Whether `text` is a few ordinary words, none of which can be a name.
fn is_plain(text: &str) -> bool {
    const UNITS: [&str; 16] = [
        "kg", "gr", "lt", "mt", "cm", "mm", "m2", "m3", "ad", "adt", "pcs", "tl", "try", "usd",
        "eur", "gbp",
    ];
    let words = fold::words(text);
    (1..=3).contains(&words.len())
        && words.iter().all(|word| {
            let as_written = &text[word.range.clone()];
            let is_word =
                suspects::is_word(as_written) && !suspects::is_name_in_any_letters(as_written);
            is_word || UNITS.contains(&word.folded.as_str())
        })
}

/// What a heading says about its column.
#[derive(Clone, Copy, PartialEq)]
enum Topic {
    Person,
    Company,
    /// `Müşteri` can be both.
    Somebody,
    Money,
    /// Quantities and ratios.
    Count,
    Date,
    /// A state or a kind, of which there are a few.
    State,
    /// What belongs to one person, company or paper.
    Id,
}

/// Folded words of headings. One can have an ending that [`product::is_one_of`] knows.
const TOPICS: [(Topic, &[&str]); 8] = [
    (
        Topic::Person,
        &[
            "yetkili",
            "personel",
            "calisan",
            "isci",
            "temsilci",
            "sorumlu",
            "sorumlusu",
            "kisi",
            "mudur",
            "sofor",
            "surucu",
            "hazirlayan",
            "onaylayan",
            "doktor",
            "hasta",
            "ogrenci",
            "ogretmen",
            "uye",
            "katilimci",
            "danisan",
            "avukat",
            "soyad",
            "soyisim",
            "surname",
            "employee",
            "person",
            "contact",
            "manager",
        ],
    ),
    (
        Topic::Company,
        &[
            "firma",
            "sirket",
            "tedarikci",
            "bayi",
            "kurum",
            "kurulus",
            "uretici",
            "company",
            "supplier",
            "vendor",
            "distributor",
        ],
    ),
    (
        Topic::Somebody,
        &[
            "musteri", "cari", "alici", "satici", "unvan", "customer", "client", "kiraci",
        ],
    ),
    (
        Topic::Money,
        &[
            "tutar", "fiyat", "maas", "ucret", "ciro", "cirosu", "bedel", "bakiye", "borc",
            "alacak", "alacagi", "maliyet", "gelir", "gider", "prim", "odeme", "matrah", "iskonto",
            "indirim", "butce", "kar", "zarar", "kazanc", "toplam", "amount", "price", "salary",
            "revenue", "cost", "total", "balance", "payment", "budget", "profit",
        ],
    ),
    (Topic::Count, &["sayi", "sayisi"]),
    (
        Topic::Date,
        &[
            "tarih", "vade", "yil", "ay", "hafta", "donem", "ceyrek", "zaman", "date", "year",
            "month", "week", "quarter", "time",
        ],
    ),
    (
        Topic::State,
        &[
            "durum", "birim", "doviz", "tur", "tip", "kategori", "oncelik", "asama", "status",
            "unit", "currency", "type", "category", "priority",
        ],
    ),
    (
        Topic::Id,
        &[
            "no", "nosu", "numara", "kod", "id", "tckn", "tc", "vkn", "kimlik", "kimligi", "iban",
            "telefon", "tel", "gsm", "cep", "faks", "fax", "phone", "eposta", "posta", "mail",
            "email", "adres", "address", "sicil", "plaka", "hesap", "hesab", "account", "code",
            "number", "sifre", "parola", "password",
        ],
    ),
];

/// Words that leave the word before them to say what the column is: `Müşteri Adı`, `Tutar (TL)`.
const PASSED_OVER: [&str; 14] = [
    "tl", "try", "usd", "eur", "euro", "gbp", "kdv", "dahil", "haric", "net", "brut", "first",
    "last", "full",
];
/// The same, and alone they are the name of a person.
const NAME_WORDS: [&str; 5] = ["ad", "isim", "ismi", "name", "adi"];

/// What the last word that says something says: `Müşteri Sayısı` is a number, `Birim Fiyat` a price.
fn topic(heading: &str) -> Option<Topic> {
    let words = fold::words(heading);
    let has = |known: &[&str]| {
        let mut words = words.iter();
        words.any(|word| product::is_one_of(known, &word.folded))
    };
    if has(&["dogum", "birth", "birthday"]) {
        return Some(Topic::Id);
    }
    if heading.contains('%') || has(&["sira"]) {
        return Some(Topic::Count);
    }
    let mut is_name = false;
    for word in words.iter().rev() {
        let word = word.folded.as_str();
        if NAME_WORDS.contains(&word) {
            is_name = true;
        } else if !PASSED_OVER.contains(&word) && !word.bytes().all(|byte| byte.is_ascii_digit()) {
            if product::is_counted(word) {
                return Some(Topic::Count);
            }
            let mut topics = TOPICS.iter();
            let topic = topics.find(|(_, known)| product::is_one_of(known, word));
            return topic.map(|(topic, _)| *topic);
        }
    }
    is_name.then_some(Topic::Person)
}

/// Both the heading and the values have to say it. Open is only sure when no single cell can be
/// anything else.
fn guess(heading: &str, values: &Values) -> Guess {
    let names = &values.names;
    if values.all == 0 {
        return Guess::Unsure;
    }
    let are_all = |count: usize| count == values.all;
    let are_numbers = (values.numbers + values.amounts) * 10 >= values.all * 9;
    let are_people = names.is_most(names.full, 80) && names.companies == 0;
    let are_companies =
        |percent| names.is_most(names.companies, percent) && !names.is_most(names.full, 50);
    let topic = topic(heading);
    let is_it = match topic {
        Some(Topic::Person) => names.is_most(names.with_name, 80),
        Some(Topic::Company) => !names.is_most(names.full, 50) && values.numbers == 0,
        Some(Topic::Money) => are_numbers,
        Some(Topic::Count) => are_all(values.numbers),
        Some(Topic::Date) => are_all(values.dates + values.numbers + values.plain),
        Some(Topic::State) => are_all(values.plain),
        Some(Topic::Id) => true,
        Some(Topic::Somebody) | None => false,
    };
    match topic {
        Some(Topic::Person) if is_it => Guess::Person,
        Some(Topic::Company) if is_it => Guess::Company,
        Some(Topic::Money) if is_it => Guess::Money,
        Some(Topic::Count | Topic::Date | Topic::State) if is_it => Guess::Open,
        Some(Topic::Id) => Guess::Hide,
        Some(Topic::Somebody) if are_people => Guess::Person,
        Some(Topic::Somebody) if are_companies(25) => Guess::Company,
        None if names.is_most(names.patterns, 50) => Guess::Hide,
        None if are_people => Guess::Person,
        None if are_companies(80) => Guess::Company,
        None if are_all(values.amounts) => Guess::Money,
        _ => Guess::Unsure,
    }
}

/// `Debug` output without anything that the user wrote.
macro_rules! say_nothing {
    ($($name:ident { $($field:ident),* })*) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    $(.field(stringify!($field), &self.$field))*
                    .finish_non_exhaustive()
            }
        }
    )*};
}

say_nothing! {
    Columns { columns, tables, refused }
    Column { places, guess }
    ColumnPlace { confirmed }
    Table { header_row, confirmed, decimal_comma }
    Refused { why, for_now }
    Answer {}
}
