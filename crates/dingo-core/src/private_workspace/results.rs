//! The way back: what an agent made in the copy, with the real names, in the folder of the user.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use dingo_mask::{unmask, Existing, Rules, Vault};
use serde::{Deserialize, Serialize};

use super::files::{self, Entry};
use super::record::{Record, ResultFolder, Returned};
use super::{private_folder, step, Busy, Error, PrivateWorkspaces, Result, RESULTS};
use crate::clock;

/// At the end of the name of a result folder while files are written into it.
const UNFINISHED: &str = " (yarım)";
/// The place for a new file in the result folder until it is complete.
const NEW: &str = ".dingo-yeni";

/// What came back from the copy. It has real names of files.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Results {
    /// The folder with the results of the session, when it has some.
    pub folder: Option<PathBuf>,
    /// What this call wrote, by the path inside `folder`.
    pub written: Vec<String>,
    /// New or changed files that were not turned back, by their name in the copy, and why.
    pub not_returned: Vec<(String, String)>,
    /// Pseudonyms in the new results that the vault does not know, each with its file. They stand
    /// there as the agent wrote them.
    pub unknown: Vec<(String, String)>,
    /// Files that the agent deleted, by their name in the copy. The real ones are still there.
    pub deleted: Vec<String>,
    /// Real files that were changed, moved or deleted since the copy was made.
    pub changed_originals: Vec<String>,
}

impl fmt::Debug for Results {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Results")
            .field("written", &self.written.len())
            .field("not_returned", &self.not_returned.len())
            .field("unknown", &self.unknown.len())
            .field("deleted", &self.deleted.len())
            .field("changed_originals", &self.changed_originals.len())
            .finish_non_exhaustive()
    }
}

/// A file with the real names, not yet in the folder of the user.
struct Turned {
    /// Its name in the copy, and the SHA-256 it has there.
    name: String,
    masked: String,
    /// The path that it gets inside the result folder.
    real: String,
    at: PathBuf,
}

impl PrivateWorkspaces {
    /// Turns the files back that are new or changed since the copy was made, into
    /// `Dingo sonuçları/<date and time>/` in the real folder. A session has one such folder, with the
    /// newest state of each file. The original files are only read.
    ///
    /// The agent must have stopped. After an error or a crash the folder has `(yarım)` in its name,
    /// and the next call finishes it.
    pub fn results(&self, session: &str) -> Result<Results> {
        let path = self.record_path(session)?;
        let _busy = Busy::with(&path)?;
        let mut record = Record::read(&path, session)?;
        record.check_usable()?;
        let vault = self.open_vault(&record.vault)?;
        let staging = self.staging(session);
        files::remove(&staging)?;
        private_folder(&staging)?;
        let done = self.turn_back(session, &mut record, &vault, &staging);
        files::remove(&staging)?;
        done
    }

    fn turn_back(
        &self,
        session: &str,
        record: &mut Record,
        vault: &Vault,
        staging: &Path,
    ) -> Result<Results> {
        let mut results = Results {
            changed_originals: changed_originals(record),
            ..Results::default()
        };
        let mut turned = Vec::new();
        let rules = Rules::parse(&record.rules)?;
        for (file, masked) in changed(&self.work(session), record, &mut results)? {
            let desk = staging.join(turned.len().to_string());
            match turn(&file, &desk, &rules, vault)? {
                Ok((real, at, unknown)) => {
                    let unknown = unknown.into_iter().map(|one| (file.name.clone(), one));
                    results.unknown.extend(unknown);
                    turned.push(Turned {
                        name: file.name,
                        masked,
                        real,
                        at,
                    });
                }
                Err(why) => results.not_returned.push((file.name, why)),
            }
            files::remove(&desk.join("masked"))?;
        }
        step();
        self.publish(session, record, turned, &mut results)?;
        results.not_returned.sort();
        Ok(results)
    }

    /// Brings `turned` into the folder of the user. Every step looks at what is there, so that a
    /// second run after a crash comes to the same end.
    fn publish(
        &self,
        session: &str,
        record: &mut Record,
        turned: Vec<Turned>,
        results: &mut Results,
    ) -> Result<()> {
        let path = self.record_path(session)?;
        let all = record.folder.join(RESULTS);
        let places = |name: &str| (all.join(name), all.join(format!("{name}{UNFINISHED}")));
        let old = record.results.as_ref().map(|old| places(&old.name));
        let is_cut_off = old.as_ref().is_some_and(|(_, open)| files::is_folder(open));
        if turned.is_empty() && !is_cut_off {
            results.folder = old.map(|(done, _)| done).filter(|it| files::is_folder(it));
            return Ok(());
        }
        if files::is_there(&all) && !files::is_folder(&all) {
            return Err(Error::Place);
        }
        fs::create_dir_all(&all)?;

        // The user can have put something else in the place of the folder.
        let fits = |(done, open): &(PathBuf, PathBuf)| match files::is_folder(open) {
            true => !files::is_there(done),
            false => !files::is_there(open) && (files::is_folder(done) || !files::is_there(done)),
        };
        let mut folder = match record.results.take() {
            Some(old) if fits(&places(&old.name)) => old,
            _ => ResultFolder {
                name: free_name(&all),
                files: BTreeMap::new(),
            },
        };
        let (done, open) = places(&folder.name);
        record.results = Some(ResultFolder {
            name: folder.name.clone(),
            files: folder.files.clone(),
        });
        record.save(&path)?;
        step();
        if files::is_folder(&done) {
            fs::rename(&done, &open)?;
        } else if !files::is_folder(&open) {
            fs::create_dir(&open)?;
        }
        step();
        for one in turned {
            let before = folder.files.remove(&one.name);
            match put(&one, &open, before.as_ref(), &folder.files)? {
                Some((file, real)) => {
                    let unknown = results.unknown.iter_mut();
                    unknown
                        .filter(|(name, _)| *name == one.name)
                        .for_each(|(name, _)| name.clone_from(&file));
                    results.written.push(file.clone());
                    let masked = one.masked;
                    let returned = Returned { masked, file, real };
                    folder.files.insert(one.name, returned);
                }
                None => {
                    results.unknown.retain(|(name, _)| *name != one.name);
                    folder
                        .files
                        .extend(before.map(|old| (one.name.clone(), old)));
                    let why = "a file or a link is in the place of its folder";
                    results.not_returned.push((one.name, why.to_owned()));
                }
            }
            step();
        }
        record.results = Some(folder);
        record.save(&path)?;
        step();
        fs::rename(&open, &done)?;
        results.folder = Some(done);
        Ok(())
    }
}

/// The files that an agent made or changed and that are not turned back yet, with their SHA-256.
fn changed(work: &Path, record: &Record, results: &mut Results) -> Result<Vec<(Entry, String)>> {
    if !files::is_folder(work) {
        return Err(Error::NoCopy);
    }
    let returned = record.results.as_ref().map(|results| &results.files);
    let mut changed = Vec::new();
    let mut deleted = record.copy.clone();
    for file in files::walk(work, None)? {
        deleted.remove(&file.name);
        if !file.is_file {
            let why = "it is a link or a hidden folder";
            results.not_returned.push((file.name, why.to_owned()));
            continue;
        }
        // The Finder makes it when the user looks at the copy.
        let is_adding_temp = record
            .adding
            .as_ref()
            .is_some_and(|batch| batch.temps.iter().any(|temp| temp == &file.name));
        if file.path.ends_with(".DS_Store") || is_adding_temp {
            continue;
        }
        let hash = match files::hash(&file.path) {
            Ok(hash) => hash,
            Err(err) => {
                let why = format!("it cannot be read: {err}");
                results.not_returned.push((file.name, why));
                continue;
            }
        };
        let old = returned.and_then(|files| files.get(&file.name));
        let is_known = record.copy.get(&file.name) == Some(&hash);
        let is_adding = record.adding.as_ref().is_some_and(|batch| {
            batch
                .files
                .iter()
                .any(|one| one.copy == file.name && one.copy_hash == hash)
        });
        if !is_known && !is_adding && !old.is_some_and(|old| old.masked == hash) {
            changed.push((file, hash));
        }
    }
    results.deleted = deleted.into_keys().collect();
    Ok(changed)
}

pub(super) fn changed_originals(record: &Record) -> Vec<String> {
    let files = record.originals.iter();
    let changed = files.filter(|(name, hash)| {
        let path = record.folder.join(name);
        !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            || !files::hash(&path).is_ok_and(|now| now == **hash)
    });
    changed.map(|(name, _)| name.clone()).collect()
}

/// The real path of a file, where it is, and the pseudonyms in it that nobody knows.
type Back = (String, PathBuf, Vec<String>);

/// Turns one file back inside `desk`, or says why that cannot be done.
fn turn(
    file: &Entry,
    desk: &Path,
    rules: &Rules,
    vault: &Vault,
) -> Result<std::result::Result<Back, String>> {
    let (masked, real) = (desk.join("masked"), desk.join("real"));
    files::copy(&file.path, &masked.join(&file.name))?;
    let report = unmask(&masked, &real, rules, vault, Existing::Refuse)?;
    if let Some((_, why)) = report.refused.into_iter().next() {
        return Ok(Err(why));
    }
    if report.written == 0 {
        return Ok(Err("hidden files are not turned back".to_owned()));
    }
    // A real name can start with a point, and then the folder looks hidden.
    let mut at = real.clone();
    while files::is_folder(&at) {
        let inside = fs::read_dir(&at)?.next().ok_or(Error::NoCopy)?;
        at = inside?.path();
    }
    let parts = at.strip_prefix(&real).unwrap_or(&at).components();
    let parts: Vec<_> = parts
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    let name = parts.join("/");
    Ok(Ok((name, at, report.unknown.into_iter().collect())))
}

/// Puts a file into the result folder, and gives its path there and its SHA-256. A file that the
/// user changed stays, and the new one gets a number. `others` are the results of other files.
/// Nothing when a folder of the path cannot be made.
fn put(
    one: &Turned,
    folder: &Path,
    before: Option<&Returned>,
    others: &BTreeMap<String, Returned>,
) -> Result<Option<(String, String)>> {
    let new = files::hash(&one.at)?;
    let is_free = |name: &str, own: Option<&str>| {
        let path = folder.join(name);
        if !files::is_there(&path) {
            return true;
        }
        let is_file = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file());
        // What is there can also be from a run that was cut off.
        let now = files::hash(&path);
        is_file && now.is_ok_and(|now| now == new || Some(now.as_str()) == own)
    };
    let is_taken = |name: &str| others.values().any(|other| other.file == name);
    let old = before.filter(|old| is_free(&old.file, Some(&old.real)));
    let name = match old {
        Some(old) => old.file.clone(),
        None => (1..)
            .map(|number| numbered(&one.real, number))
            .find(|name| !is_taken(name) && is_free(name, None))
            .expect("some number is free"),
    };
    let mut path = folder.to_owned();
    let (parents, _) = name.rsplit_once('/').unwrap_or_default();
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        path.push(part);
        if !files::is_there(&path) {
            fs::create_dir(&path)?;
        } else if !files::is_folder(&path) {
            return Ok(None);
        }
    }
    publish(&one.at, &folder.join(NEW), &folder.join(&name))?;
    Ok(Some((name, new)))
}

/// Writes `to` in one step inside the result folder, where `new` is owned by `results`.
fn publish(from: &Path, new: &Path, to: &Path) -> std::io::Result<()> {
    match fs::remove_file(new) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut file = fs::File::create_new(new)?;
    std::io::copy(&mut fs::File::open(from)?, &mut file)?;
    file.sync_all()?;
    fs::rename(new, to)
}

/// `a/b.csv`, `a/b (2).csv`, `a/b (3).csv` …
fn numbered(name: &str, number: usize) -> String {
    if number == 1 {
        return name.to_owned();
    }
    let start = name.rfind('/').map_or(0, |at| at + 1);
    let end = name[start..].rfind('.').filter(|at| *at > 0);
    let (stem, ending) = name.split_at(end.map_or(name.len(), |at| start + at));
    format!("{stem} ({number}){ending}")
}

/// A name for a new result folder: the date and the time, as `2026-12-28 05.41`.
fn free_name(all: &Path) -> String {
    let now = clock::iso8601_at(clock::now_ms());
    let now = now[..16].replace('T', " ").replace(':', ".");
    let is_free = |name: &String| {
        let open = all.join(format!("{name}{UNFINISHED}"));
        !files::is_there(&all.join(name)) && !files::is_there(&open)
    };
    let names = (1..).map(|number| match number {
        1 => now.clone(),
        _ => format!("{now} ({number})"),
    });
    names
        .into_iter()
        .find(is_free)
        .expect("some number is free")
}
