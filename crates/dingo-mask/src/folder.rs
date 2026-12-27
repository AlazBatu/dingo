//! Turns a whole folder into another one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::rules::Rules;
use crate::turn::{Masker, Refusal, Turn, Unmasker};
use crate::vault::Vault;
use crate::xlsx::{self, Notes};
use crate::{csv, files, Error, Result};

/// The name of the rules file, which is never copied.
pub const RULES_FILE: &str = "dingo-mask.toml";

/// What to do when the target folder already has something in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    Refuse,
    /// Write over files with the same name. Other files stay.
    Overwrite,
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
    /// What the copy of a workbook does not have, because it cannot be masked.
    pub dropped: Vec<(String, String)>,
    /// Replaced values by kind.
    pub replaced: BTreeMap<String, u64>,
    /// Values that come back in another spelling, because one pseudonym stands for all of them.
    pub other_spelling: u64,
    /// Cells of a `multiply` column that were hidden because they are no number.
    pub not_numbers: u64,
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
/// the saved vault before the first file with it is written.
pub fn mask(
    source: &Path,
    target: &Path,
    rules: &Rules,
    vault: &mut Vault,
    existing: Existing,
) -> Result<Report> {
    check(source, target, vault, existing)?;
    let walk = Walk::of(source)?;
    let mut masker = Masker::new(vault);
    for file in &walk.files {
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
    masker.finish_learning();

    let mut report = Report::default();
    let mut taken = BTreeSet::new();
    for parts in &walk.left_out {
        report
            .left_out
            .push(turned_parts(&mut masker, parts).join("/"));
    }
    for file in &walk.files {
        let parts = turned_parts(&mut masker, &file.parts);
        let shown = parts.join("/");
        masker.counts = Default::default();
        let mut notes = Notes::default();
        let turned = read(&file.path)
            .and_then(|bytes| turn_file(&mut masker, &bytes, &file.parts, rules, &mut notes));
        masker.vault.save()?;
        let written = turned.and_then(|bytes| write(target, &parts, &bytes, &mut taken));
        if let Err(Refusal(why)) = written {
            report.refused.push((shown, why));
            continue;
        }
        report.written += 1;
        report.free_text += usize::from(matches!(Kind::of(&file.parts), Some(Kind::Text)));
        for place in notes.unruled {
            report.unruled.push((shown.clone(), place));
        }
        for what in notes.dropped {
            report.dropped.push((shown.clone(), what));
        }
        for (label, count) in std::mem::take(&mut masker.counts.replaced) {
            *report.replaced.entry(label).or_default() += count;
        }
        report.other_spelling += masker.counts.other_spelling;
        report.not_numbers += masker.counts.not_numbers;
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
    check(source, target, vault, existing)?;
    let walk = Walk::of(source)?;
    let mut report = Report {
        left_out: walk.left_out.iter().map(|parts| parts.join("/")).collect(),
        ..Report::default()
    };
    let mut unmasker = Unmasker::new(vault);
    let mut taken = BTreeSet::new();
    for file in &walk.files {
        let parts: Vec<_> = turned_parts(&mut unmasker, &file.parts)
            .iter()
            .map(|part| file_name(part))
            .collect();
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
    let kind = Kind::of(parts).ok_or(Refusal::new("it is not a csv, xlsx, txt or md file"))?;
    if matches!(kind, Kind::Xlsx) {
        return xlsx::turn(turn, bytes, &path, rules, notes);
    }
    let text = std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'));
    let text = text.ok_or(Refusal::new("it is not saved as UTF-8"))?;
    if turn.has_key_in(text) {
        return Err(holds_key());
    }
    let (mark, text) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let turned = match kind {
        Kind::Csv => csv::turn(turn, text, &rules.table(&path, None), &mut notes.unruled)?,
        _ => turn.free(text).unwrap_or_else(|| text.to_owned()),
    };
    Ok(format!("{mark}{turned}").into_bytes())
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

fn check(source: &Path, target: &Path, vault: &Vault, existing: Existing) -> Result<()> {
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
    Ok(())
}

/// The path without links, also when its last parts do not exist yet.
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
        walk.add(source, &[])?;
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
            if skipped || !is_text || kind.is_symlink() {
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
