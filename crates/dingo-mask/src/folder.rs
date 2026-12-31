//! Turns a whole folder into another one.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[path = "encoding.rs"]
mod encoding;

use crate::leak::{Numbers, Search, Seen, Text};
use crate::names::Reader;
use crate::rules::Rules;
use crate::turn::{Masker, Refusal, Turn, Unmasker};
use crate::vault::Vault;
use crate::xlsx::{self, Notes};
use crate::{csv, decode, files, Error, Result};

/// The name of the rules file, which is never copied.
pub const RULES_FILE: &str = "dingo-mask.toml";

/// What to do when the target folder already has something in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    Refuse,
    /// Write over files with the same name. Other files stay.
    Overwrite,
}

/// Places in one file that stay as they are, by the reason. A reader has to look at them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub file: String,
    /// A short value inside another word, such as the first letters of a longer one.
    pub inside: u64,
    /// A value that is too short to be replaced in text.
    pub tiny: u64,
    /// A single word that also stands where no rule names it.
    pub unnamed: u64,
    /// A first or last name alone, far from the whole one, or an ordinary word that is also a name.
    pub alone: u64,
}

/// What happened. Files are named as in the masked folder.
#[derive(Debug, Default)]
pub struct Report {
    /// Files in the target folder.
    pub written: usize,
    /// Of these, how many hold free text, where only known values and patterns are found.
    pub free_text: usize,
    /// Files that were not copied, and why.
    pub refused: Vec<(String, String)>,
    /// Files that are never copied, such as hidden ones and links.
    pub left_out: Vec<String>,
    /// Where no rule says what the cells are. They were hidden.
    pub unruled: Vec<(String, String)>,
    /// Columns with the rule `multiply` that look like a quantity or a ratio.
    pub counted: Vec<(String, String)>,
    /// Where a formula multiplies or divides two numbers of `multiply` columns.
    pub crossed: Vec<(String, String)>,
    /// What the copy of a workbook does not have, because it cannot be masked.
    pub dropped: Vec<(String, String)>,
    /// Where a value of the vault can still be. Nothing else in the copies looks like one.
    pub left: Vec<Left>,
    /// Replaced values by kind.
    pub replaced: BTreeMap<String, u64>,
    /// Values in another spelling than their first, such as `Kişi_014v2`.
    pub other_spelling: u64,
    /// Names that fit several values, and so have a pseudonym that belongs to none of them.
    pub unclear: u64,
    /// Cells of a `multiply` column that were hidden because they are no number.
    pub not_numbers: u64,
    /// Cells that look as if they hold several names, one of which is not searched for in free text:
    /// a department, a place, a single letter, or `Kaya ve Oğulları`, which can be one or two.
    pub not_searched: u64,
    /// How many pseudonyms were turned back.
    pub turned_back: u64,
    /// Pseudonyms that the vault does not know. They stay as they are.
    pub unknown: BTreeSet<String>,
}

struct Source {
    path: PathBuf,
    /// The parts of the path inside the folder.
    parts: Vec<String>,
}

#[derive(Default)]
struct Walk {
    files: Vec<Source>,
    left_out: Vec<Vec<String>>,
}

/// Writes a masked copy of `source` to `target`. The source is only read. Every pseudonym is in
/// the saved vault before the first file with it is written, and no file is written before its
/// finished copy was searched once more for the values in the vault.
pub fn mask(
    source: &Path,
    target: &Path,
    rules: &Rules,
    vault: &mut Vault,
    existing: Existing,
) -> Result<Report> {
    mask_with(source, target, rules, vault, existing, |_| {})
}

/// `ready` can change the masker before it replaces anything.
fn mask_with(
    source: &Path,
    target: &Path,
    rules: &Rules,
    vault: &mut Vault,
    existing: Existing,
    ready: impl FnOnce(&mut Masker<'_>),
) -> Result<Report> {
    let target = &check(source, target, vault, existing)?;
    let walk = Walk::of(source)?;
    let mut masker = Masker::new(vault);
    for (number, file) in walk.files.iter().enumerate() {
        masker.start_file(number);
        // What refuses the file refuses it again below.
        if let Ok(bytes) = fs::read(&file.path) {
            let _ = turn_file(
                &mut masker,
                &bytes,
                &file.parts,
                rules,
                &mut Notes::default(),
            );
        }
    }
    let mut search = masker.finish_learning();
    ready(&mut masker);

    let mut report = Report::default();
    let mut taken = BTreeSet::new();
    for parts in &walk.left_out {
        let parts = turned_parts(&mut masker, parts);
        let (shown, _) = look_at_name(&mut search, masker.vault, &parts);
        report.left_out.push(shown);
    }
    for (number, file) in walk.files.iter().enumerate() {
        masker.start_file(number);
        let parts = turned_parts(&mut masker, &file.parts);
        let (shown, in_name) = look_at_name(&mut search, masker.vault, &parts);
        masker.counts = Default::default();
        let mut notes = Notes::default();
        let turned = read(&file.path)
            .and_then(|bytes| turn_file(&mut masker, &bytes, &file.parts, rules, &mut notes));
        masker.vault.save()?;
        let written = turned.and_then(|bytes| {
            let mut seen = in_name?;
            seen += look_at(&mut search, masker.vault, &bytes, &file.parts, rules)?;
            write(target, &parts, &bytes, &mut taken)?;
            Ok(seen)
        });
        let seen = match written {
            Ok(seen) => seen,
            Err(Refusal(why)) => {
                report.refused.push((shown, why));
                continue;
            }
        };
        if seen.left() > 0 {
            report.left.push(Left {
                file: shown.clone(),
                inside: seen.inside,
                tiny: seen.tiny,
                unnamed: seen.unnamed,
                alone: seen.alone,
            });
        }
        report.written += 1;
        report.free_text += usize::from(matches!(Kind::of(&file.parts), Some(Kind::Text)));
        for place in notes.unruled {
            report.unruled.push((shown.clone(), place));
        }
        for place in notes.counted {
            report.counted.push((shown.clone(), place));
        }
        for place in notes.crossed {
            report.crossed.push((shown.clone(), place));
        }
        for what in notes.dropped {
            report.dropped.push((shown.clone(), what));
        }
        for (label, count) in std::mem::take(&mut masker.counts.replaced) {
            *report.replaced.entry(label).or_default() += count;
        }
        report.unclear += masker.counts.unclear;
        report.other_spelling += masker.counts.other_spelling;
        report.not_numbers += masker.counts.not_numbers;
        report.not_searched += masker.counts.not_searched;
    }
    Ok(report)
}

/// Writes a copy of `source` with the real values to `target`.
pub fn unmask(
    source: &Path,
    target: &Path,
    rules: &Rules,
    vault: &Vault,
    existing: Existing,
) -> Result<Report> {
    let target = &check(source, target, vault, existing)?;
    let walk = Walk::of(source)?;
    let rules = &rules.for_unmasking();
    let mut report = Report {
        left_out: walk.left_out.iter().map(|parts| parts.join("/")).collect(),
        ..Report::default()
    };
    let mut unmasker = Unmasker::new(vault);
    let mut taken = BTreeSet::new();
    for file in &walk.files {
        let parts = real_parts(&mut unmasker, &file.parts);
        let written = read(&file.path)
            .and_then(|bytes| {
                turn_file(&mut unmasker, &bytes, &parts, rules, &mut Notes::default())
            })
            .and_then(|bytes| write(target, &parts, &bytes, &mut taken));
        match written {
            Ok(()) => report.written += 1,
            Err(Refusal(why)) => report.refused.push((file.parts.join("/"), why)),
        }
    }
    report.turned_back = unmasker.turned;
    report.unknown = unmasker.unknown;
    Ok(report)
}

/// Shows `reader` every text of a masked folder and the names in it, at the places where masking
/// hides something. Gives the files that cannot be read, and why.
pub(crate) fn read_masked(
    masked: &Path,
    rules: &Rules,
    vault: &Vault,
    reader: &mut Reader<'_>,
) -> Result<Vec<(String, String)>> {
    if !masked.is_dir() {
        return Err(Error::Folder("the masked folder does not exist"));
    }
    let mut unmasker = Unmasker::new(vault);
    let mut unread = Vec::new();
    let mut folders = BTreeSet::new();
    for file in Walk::of(masked)?.files {
        let (name, inside) = file.parts.split_last().expect("a file has a name");
        for length in 1..=inside.len() {
            if folders.insert(inside[..length].to_vec()) {
                reader.file_name(&inside[length - 1]);
            }
        }
        reader.file_name(split_ending(name).0);
        // The rules know the real path.
        let parts = real_parts(&mut unmasker, &file.parts);
        let done = read(&file.path).and_then(|bytes| match Kind::of(&parts) {
            Some(Kind::Xlsx) => xlsx::read(reader, &bytes, &parts.join("/"), rules),
            _ => turn_file(reader, &bytes, &parts, rules, &mut Notes::default()).map(drop),
        });
        if let Err(Refusal(why)) = done {
            unread.push((file.parts.join("/"), why));
        }
    }
    Ok(unread)
}

/// Searches the names of a file and its folders, and gives the path as it can be shown.
fn look_at_name(
    search: &mut Search,
    vault: &Vault,
    parts: &[String],
) -> (String, Result<Seen, Refusal>) {
    let path = parts.join("/");
    let name = parts.last().map_or("", String::as_str);
    // Where the ending starts, no word goes on.
    let (stem, ending) = path.split_at(path.len() - split_ending(name).1.len());
    let mut seen = Seen::default();
    for text in [stem, ending] {
        seen += look(search, vault, text, Numbers::All);
    }
    if seen.leaks > 0 {
        let why = Refusal::new("a real value is left in its name or its folders");
        return ("(a name that cannot be shown)".to_owned(), Err(why));
    }
    (path, Ok(seen))
}

/// Searches the finished copy of a file. `parts` is the real path, which the rules know.
fn look_at(
    search: &mut Search,
    vault: &Vault,
    bytes: &[u8],
    parts: &[String],
    rules: &Rules,
) -> Result<Seen, Refusal> {
    // The places in a text are kept in 32 bits.
    if u32::try_from(bytes.len()).is_err() {
        return Err(Refusal::new("it is too large"));
    }
    let mut seen = Seen::default();
    if matches!(Kind::of(parts), Some(Kind::Xlsx)) {
        for place in xlsx::places(bytes)? {
            let mut found = Seen::default();
            if !place.is_id {
                found = look(search, vault, &place.text, place.numbers);
            } else if search.is_value(&place.text) {
                found.leaks = 1;
            }
            if found.leaks > 0 {
                return Err(Refusal(format!("a real value is left in {}", place.part)));
            }
            if !place.counts {
                found = Seen::default();
            }
            seen += found;
        }
        return Ok(seen);
    }
    let text = text_of(bytes)?;
    if matches!(Kind::of(parts), Some(Kind::Csv)) {
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        for cell in csv::cells(text, &rules.table(&parts.join("/"), None))? {
            let is_number = csv::is_number(&cell);
            let numbers = if is_number {
                Numbers::None
            } else {
                Numbers::All
            };
            seen += look(search, vault, &cell, numbers);
        }
    } else {
        seen += look(search, vault, &text, Numbers::All);
    }
    if seen.leaks > 0 {
        return Err(Refusal::new("a real value is left in its text"));
    }
    Ok(seen)
}

/// Searches a finished text for values that must not be there and for places that can have one.
pub(crate) fn look(search: &mut Search, vault: &Vault, text: &str, numbers: Numbers) -> Seen {
    let mut look = |text: &str| {
        let known = vault.labels().find(text).into_iter();
        let known = known.filter(|found| vault.real(found).is_some());
        let pseudonyms: Vec<_> = known.map(|found| found.range).collect();
        search.look(&Text { text, numbers }, &pseudonyms)
    };
    let mut seen = look(text);
    if let Some(decoded) = decode::decoded(text) {
        seen.leaks += look(&decoded).leaks;
    }
    seen
}

enum Kind {
    Csv,
    Text,
    Xlsx,
}

impl Kind {
    fn of(parts: &[String]) -> Option<Self> {
        let (_, ending) = split_ending(parts.last()?);
        match ending.to_ascii_lowercase().as_str() {
            ".csv" => Some(Self::Csv),
            ".txt" | ".md" => Some(Self::Text),
            ".xlsx" => Some(Self::Xlsx),
            _ => None,
        }
    }
}

fn split_ending(name: &str) -> (&str, &str) {
    name.split_at(name.rfind('.').unwrap_or(name.len()))
}

/// `parts` is the real path, which the rules know.
fn turn_file(
    turn: &mut dyn Turn,
    bytes: &[u8],
    parts: &[String],
    rules: &Rules,
    notes: &mut Notes,
) -> Result<Vec<u8>, Refusal> {
    let path = parts.join("/");
    let kind = Kind::of(parts).ok_or_else(unknown_kind)?;
    if matches!(kind, Kind::Xlsx) {
        return xlsx::turn(turn, bytes, &path, rules, notes);
    }
    let text = text_of(bytes)?;
    if turn.has_key_in(&text) {
        return Err(holds_key());
    }
    let (mut mark, body) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", &*text),
    };
    let turned = match kind {
        Kind::Csv => csv::turn(turn, body, &rules.table(&path, None), notes)?,
        _ => turn.free(body).unwrap_or_else(|| body.to_owned()),
    };
    // Keep a UTF-8 mark if stripping a UTF-16 BOM would leave bytes ambiguous with Windows-1254.
    if mark.is_empty() && encoding::needs_utf8_bom(turned.as_bytes()) {
        mark = "\u{feff}";
    }
    Ok(format!("{mark}{turned}").into_bytes())
}

fn unknown_kind() -> Refusal {
    Refusal::new("it is not a csv, xlsx, txt or md file")
}

fn text_of(bytes: &[u8]) -> Result<Cow<'_, str>, Refusal> {
    encoding::decode(bytes).map_err(Refusal::new)
}

/// What a real file holds, for the question what its columns are.
pub(crate) enum Content {
    Csv(String),
    Xlsx(Vec<u8>),
    /// Free text, which has no columns.
    Text,
}

/// Reads every file of a real folder that masking would copy, by its path inside the folder. Gives
/// the paths of those that are never copied.
pub(crate) fn read_real(
    folder: &Path,
    each: &mut dyn FnMut(String, Result<Content, Refusal>),
) -> Result<Vec<String>> {
    if !folder.is_dir() {
        return Err(Error::Folder("the source folder does not exist"));
    }
    let walk = Walk::of(folder)?;
    for file in &walk.files {
        let content = read(&file.path).and_then(|bytes| {
            Ok(match Kind::of(&file.parts).ok_or_else(unknown_kind)? {
                Kind::Xlsx => Content::Xlsx(bytes),
                Kind::Text => text_of(&bytes).map(|_| Content::Text)?,
                Kind::Csv => {
                    let text = text_of(&bytes)?;
                    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    Content::Csv(text.to_owned())
                }
            })
        });
        each(file.parts.join("/"), content);
    }
    let left_out = walk.left_out.iter();
    Ok(left_out.map(|parts| parts.join("/")).collect())
}

pub(crate) fn holds_key() -> Refusal {
    Refusal::new("it holds the key of the vault")
}

fn turned_parts(turn: &mut dyn Turn, parts: &[String]) -> Vec<String> {
    let turned = parts.iter().enumerate().map(|(at, part)| {
        // The ending decides how the file is read, so it is not part of a name.
        let (name, ending) = if at + 1 == parts.len() {
            split_ending(part)
        } else {
            (part.as_str(), "")
        };
        let name = turn.free(name).unwrap_or_else(|| name.to_owned());
        let ending = turn.free(ending).unwrap_or_else(|| ending.to_owned());
        name + &ending
    });
    turned.collect()
}

/// The path that a masked file has when it is turned back.
fn real_parts(unmasker: &mut Unmasker<'_>, parts: &[String]) -> Vec<String> {
    let parts = turned_parts(unmasker, parts).into_iter();
    parts.map(|part| file_name(&part)).collect()
}

/// A real value can have signs that no file name has. A `/` in it must not lead to another folder.
fn file_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    match name.as_str() {
        "." | ".." => "-".to_owned(),
        _ => name,
    }
}

fn read(path: &Path) -> Result<Vec<u8>, Refusal> {
    fs::read(path).map_err(|err| Refusal(format!("it cannot be read: {err}")))
}

fn write(
    target: &Path,
    parts: &[String],
    bytes: &[u8],
    taken: &mut BTreeSet<String>,
) -> Result<(), Refusal> {
    if !taken.insert(crate::fold::same_value_key(&parts.join("/"))) {
        return Err(Refusal::new("another file gets the same name"));
    }
    let failed = |err: Error| Refusal(format!("it cannot be written: {err}"));
    let mut path = target.to_owned();
    let (name, folders) = parts.split_last().ok_or(Refusal::new("it has no name"))?;
    for folder in folders {
        path.push(folder);
        // An agent can put a link into the masked folder that leads out of it.
        if fs::symlink_metadata(&path).is_ok_and(|found| found.is_symlink()) {
            return Err(Refusal::new("a link is in the place of its folder"));
        }
    }
    files::create_private_dir(&path).map_err(failed)?;
    files::replace(&path.join(name), bytes).map_err(failed)
}

/// Gives the full path of `target`.
fn check(source: &Path, target: &Path, vault: &Vault, existing: Existing) -> Result<PathBuf> {
    let source = fs::canonicalize(source)
        .ok()
        .filter(|source| source.is_dir())
        .ok_or(Error::Folder("the source folder does not exist"))?;
    if existing == Existing::Refuse {
        let used = match fs::read_dir(target) {
            Ok(mut found) => found.next().is_some(),
            Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        };
        if used {
            return Err(Error::Folder(
                "the target is already there and not empty; --overwrite writes over its files",
            ));
        }
    }
    let target = resolve(target)?;
    if target.starts_with(&source) || source.starts_with(&target) {
        return Err(Error::Folder("one of the two folders is inside the other"));
    }
    let vault_file = resolve(vault.path())?;
    if vault_file.starts_with(&source) || vault_file.starts_with(&target) {
        return Err(Error::Folder(
            "the vault is inside one of the folders; keep it where no agent reads",
        ));
    }
    let key_file = vault.key_file().map(resolve).transpose()?;
    if key_file.is_some_and(|key| key.starts_with(&source) || key.starts_with(&target)) {
        return Err(Error::Folder(
            "the key file is inside one of the folders; keep it where no agent reads",
        ));
    }
    Ok(target)
}

/// The path without links, also when its last parts do not exist yet. Windows takes a name that
/// ends in a space or a dot only in such a path.
fn resolve(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let mut missing = Vec::new();
    for existing in path.ancestors() {
        if let Ok(mut found) = fs::canonicalize(existing) {
            found.extend(missing.iter().rev());
            return Ok(found);
        }
        missing.extend(existing.file_name());
    }
    Ok(path)
}

impl Walk {
    fn of(source: &Path) -> Result<Self> {
        let mut walk = Self::default();
        // See [`resolve`] for why it is the full path.
        walk.add(&fs::canonicalize(source)?, &[])?;
        Ok(walk)
    }

    fn add(&mut self, folder: &Path, parts: &[String]) -> Result<()> {
        let mut entries = fs::read_dir(folder)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let readable = name.to_str().map(str::to_owned);
            let is_text = readable.is_some();
            let name = readable.unwrap_or_else(|| "(a name that is no text)".to_owned());
            let parts = [parts, std::slice::from_ref(&name)].concat();
            let kind = entry.file_type()?;
            let skipped = name.starts_with(['.', '~']) || name == RULES_FILE;
            // Links, and pipes and devices, which would never come to an end.
            let is_special = !kind.is_dir() && !kind.is_file();
            if skipped || !is_text || is_special {
                self.left_out.push(parts);
            } else if kind.is_dir() {
                self.add(&entry.path(), &parts)?;
            } else {
                self.files.push(Source {
                    path: entry.path(),
                    parts,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Key, KeySource};

    fn workbook(cell: &str, comment: &str) -> Vec<u8> {
        use std::io::Write as _;
        const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let text = |text: &str| format!("<t xml:space=\"preserve\">{text}</t>");
        let parts = [
            (
                "xl/workbook.xml",
                format!(
                    "<workbook xmlns:r=\"{REL}\"><sheets><sheet name=\"Sheet1\" r:id=\"a\"/></sheets></workbook>"
                ),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                "<Relationships><Relationship Id=\"a\" Target=\"worksheets/sheet1.xml\"/></Relationships>"
                    .to_owned(),
            ),
            (
                "xl/worksheets/sheet1.xml",
                format!(
                    "<worksheet><sheetData><row><c t=\"inlineStr\"><is><t>Not</t></is></c></row>\
                     <row><c t=\"inlineStr\"><is>{}</is></c></row></sheetData></worksheet>",
                    text(cell)
                ),
            ),
            (
                "xl/comments1.xml",
                format!("<comments><comment><text><r>{}</r></text></comment></comments>", text(comment)),
            ),
        ];
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in parts {
            let options = zip::write::SimpleFileOptions::default();
            archive.start_file(name, options).unwrap();
            archive.write_all(text.as_bytes()).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    /// With nothing that finds values, the last check has to refuse every file with one. Only the
    /// columns that hold names are hidden, which is how the vault learns them.
    #[test]
    fn the_last_check_refuses_every_file_without_the_search() {
        let desk = std::env::temp_dir().join(format!("dingo-mask-blind-{}", std::process::id()));
        let desk = &desk;
        let _ = fs::remove_dir_all(desk);
        let write_bytes = |path: &str, bytes: &[u8]| {
            let path = desk.join("real").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        let write = |path: &str, text: &str| write_bytes(path, text.as_bytes());
        write("adlar.csv", "Yetkili\nAyşe Yılmaz\nArçelik\nAli\nKaya\nDr. Selin Aksoy\nSelin Aksoy\n\"KARATAŞ, Elif\"\n");
        let spellings = [
            "Ayşe Yılmaz",
            "Arçelik2025 bütçesi",
            "TelAyşe Yılmaz",
            "2Ayşe Yılmaz",
            "AyşeYılmaz",
            "AYŞEYILMAZLAR",
            "xayse-yilmazx",
            "A.y.ş.e Y ı l m a z",
            "A\u{ad}yşe\nYılmaz",
            "Ays\u{327}e _ Yılmaz",
            "arçeliği",
            "telarçelikten",
            "Ａｒçelik",
            "TelAli",
            "Ali2",
            "(ali)",
            "ALİnin",
            "KAYA'dan",
            // The table has another spelling of these first.
            "Selin Aksoy",
            "Elif Karataş",
        ];
        for (at, text) in spellings.iter().enumerate() {
            write(&format!("{at}.txt"), text);
            write(&format!("{at}.md"), &format!("# {text}\n"));
            write(&format!("{at}.csv"), &format!("Not\n\"{text}\"\n"));
            write_bytes(&format!("c{at}.xlsx"), &workbook(text, "yok"));
            write_bytes(&format!("d{at}.xlsx"), &workbook("yok", text));
            let name = text.replace('\n', " ");
            write(&format!("a{at}/{name}.txt"), "yok");
            write(&format!("b{at}/{name}/a.txt"), "yok");
        }
        write_bytes("temiz.xlsx", &workbook("Kalite", "ve kayak"));
        write("temiz.txt", "Kalite ve kayak, 2025.");

        let rules = "[[file]]\nmatch = \"*\"\nother_text = \"text\"\ncolumns = { Yetkili = \"person\", Not = \"text\" }";
        let rules = Rules::parse(rules).unwrap();
        let key = Key::from_hex(&"0f".repeat(32)).unwrap();
        let vault = desk.join("safe/vault");
        let mut vault = Vault::create(&vault, &KeySource::Given(key)).unwrap();
        let (real, masked) = (desk.join("real"), desk.join("masked"));
        let mut run = |ready: fn(&mut Masker<'_>)| {
            let over = Existing::Overwrite;
            mask_with(&real, &masked, &rules, &mut vault, over, ready).unwrap()
        };
        let report = run(|masker| masker.blind());
        let left: Vec<_> = Walk::of(&masked).unwrap().files;
        let left: Vec<_> = left.iter().map(|file| file.parts.join("/")).collect();
        assert_eq!(left, ["adlar.csv", "temiz.txt", "temiz.xlsx"]);
        assert_eq!(report.refused.len(), 7 * spellings.len());
        let said = format!("{report:?}").to_lowercase();
        for value in ["yşe", "ılmaz", "rçelik", "ali2", "(ali)", "kaya"] {
            assert!(!said.contains(value), "{value}: {said}");
        }
        for (_, why) in &report.refused {
            assert!(why.starts_with("a real value is left in"), "{why}");
        }

        // With the search only the wide letters are left for the check.
        let report = run(|_| {});
        assert_eq!(report.refused.len(), 7, "{:?}", report.refused);
        fs::remove_dir_all(desk).unwrap();
    }
}
