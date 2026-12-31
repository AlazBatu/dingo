//! New files placed in the real folder after a private session has already started a chat.
//!
//! Files move only forward, one at a time. Nothing in the copy is ever deleted here, and no
//! temporary file is ever created inside the copy: each masked file is finished in
//! `private-vault/staging`, recorded in `record.placing`, and linked into place with
//! `fs::hard_link` so an existing file is never overwritten.
//!
//! [`Added`] holds real file names for the user. Its `Debug` output, its `Display` text and every
//! [`Error`] hold none.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use dingo_mask::names;
use dingo_mask::{Existing, Rules, Vault, RULES_FILE};
use serde::{Deserialize, Serialize};

use super::files::{self, Entry};
use super::record::{NotAdded, Placing, Record};
use super::results::changed_originals;
use super::{private_folder, step, Busy, Error, Prepared, PrivateWorkspaces, Result, RESULTS};
use crate::trust::sha256_hex;

/// Overall state of checking the real folder for files added after the copy was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddedState {
    /// Every new file is in the copy (or there was none).
    Ready,
    /// At least one file waits for an answer of the user.
    Waiting,
    /// No question is open, but at least one file could not be added.
    Incomplete,
}

/// What happened when checking the real folder for files added after the copy was made.
#[derive(Clone, Default)]
pub struct Added {
    /// Real relative paths of new files placed into the masked copy during this call.
    pub added: Vec<String>,
    /// Real relative paths of new files kept out until their open questions are answered.
    pub waiting: Vec<String>,
    /// Real relative paths of new files that were not added, and why in plain words without real
    /// names.
    pub not_added: Vec<(String, String)>,
    /// Real files from `originals` that were changed, moved or deleted since they were copied.
    pub changed_originals: Vec<String>,
    /// Open questions for `waiting`, in the same form as [`Prepared`] so the existing answer calls
    /// work without making the copy anew. The files in `waiting` are not in `work` yet.
    pub pending: Option<Prepared>,
    /// Fingerprint over the waiting files and their questions; sent back with each answer.
    pub pending_version: Option<String>,
    /// True when at least one `not_added` entry is new (or unreadable and retried) in this call.
    has_new_not_added: bool,
}

impl Added {
    /// Whether every new file is in the copy, some wait for answers, or some could not be added.
    pub fn state(&self) -> AddedState {
        if self.pending.is_some() || !self.waiting.is_empty() {
            AddedState::Waiting
        } else if !self.not_added.is_empty() {
            AddedState::Incomplete
        } else {
            AddedState::Ready
        }
    }

    /// Whether this result has news for the chat notice. Remembered failures with unchanged
    /// content stay in [`Added::not_added`] and [`AddedState::Incomplete`] without repeating the
    /// notice every turn.
    pub(crate) fn should_notify(&self) -> bool {
        !self.added.is_empty() || !self.waiting.is_empty() || self.has_new_not_added
    }
}

impl fmt::Debug for Added {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Added")
            .field("state", &self.state())
            .field("added", &self.added.len())
            .field("waiting", &self.waiting.len())
            .field("not_added", &self.not_added.len())
            .field("changed_originals", &self.changed_originals.len())
            .field("pending", &self.pending.is_some())
            .field("pending_version", &self.pending_version.is_some())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Added {
    /// Count-only summary without real names, safe for chat notices.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.added.is_empty() {
            parts.push(format!(
                "{} added to the masked copy",
                count_files(self.added.len())
            ));
        }
        match self.state() {
            AddedState::Waiting => {
                if !self.waiting.is_empty() {
                    parts.push(format!(
                        "{} waiting for your answers before the agent can see them",
                        count_files(self.waiting.len())
                    ));
                }
                if !self.not_added.is_empty() {
                    parts.push(format!(
                        "{} could not be added",
                        count_files(self.not_added.len())
                    ));
                }
            }
            AddedState::Incomplete => {
                parts.push(format!(
                    "no questions are open, but {} could not be added",
                    count_files(self.not_added.len())
                ));
            }
            AddedState::Ready => {}
        }
        write!(f, "{}", parts.join("; "))
    }
}

struct MaskedOne {
    copy: String,
    copy_hash: String,
    staged: PathBuf,
}

enum MaskOutcome {
    Ready(MaskedOne),
    Waiting,
    NotAdded(String),
}

/// What every file of one call is masked and placed with.
struct Desk<'a> {
    path: &'a Path,
    work: &'a Path,
    staging: &'a Path,
    waiting_src: &'a Path,
    vault_file: &'a Path,
    rules: &'a Rules,
    rules_toml: &'a String,
}

impl PrivateWorkspaces {
    /// Looks for files in the real folder that were not in `originals`, masks ready ones in
    /// staging using this folder's vault and rules, and links them into the copy one at a time
    /// without overwriting or deleting anything. Files with open questions stay out and are
    /// returned in [`Added::waiting`] with [`Added::pending`] and [`Added::pending_version`].
    ///
    /// Runs only while no turn works in the copy, under the same locks as
    /// [`begin_turn`](Self::begin_turn) and [`results`](Self::results).
    pub fn add_new_files(&self, session: &str) -> Result<Added> {
        if !cfg!(target_os = "macos") {
            return Err(Error::NotMac);
        }
        let path = self.record_path(session)?;
        // Same lock order as `bring_results_again`: turn lock first, then `Busy`.
        let _no_turn = self.stop_turns(session)?;
        let _busy = Busy::with(&path)?;
        let mut record = Record::read(&path, session)?;
        record.check_usable()?;
        let work = self.work(session);
        if !files::is_folder(&work) {
            return Err(Error::NoCopy);
        }

        // Clear staging before any closed-folder check so a leftover hard link drops to one name.
        let staging = self.staging(session);
        files::remove(&staging)?;
        settle_placing(&path, &work, &mut record)?;

        let changed = changed_originals(&record);
        let candidates = new_candidates(&record)?;
        let candidate_names: BTreeSet<&str> =
            candidates.iter().map(|entry| entry.name.as_str()).collect();
        prune_not_added(&path, &mut record, &candidate_names)?;
        if candidates.is_empty() {
            return Ok(Added {
                changed_originals: changed,
                ..Added::default()
            });
        }

        private_folder(&staging)?;
        let done =
            self.process_candidates(&path, &work, &staging, &mut record, candidates, changed);
        let _ = files::remove(&staging);
        done
    }

    fn process_candidates(
        &self,
        path: &Path,
        work: &Path,
        staging: &Path,
        record: &mut Record,
        candidates: Vec<Entry>,
        changed: Vec<String>,
    ) -> Result<Added> {
        let waiting_src = staging.join("waiting-src");
        let rules = self.rules(&record.vault)?;
        let rules_toml = rules.to_toml()?;
        let vault_file = self.vault_folder(&record.vault).join("vault");

        let mut added = Added {
            changed_originals: changed,
            ..Added::default()
        };
        let mut waiting_hashes = Vec::new();

        let desk = Desk {
            path,
            work,
            staging,
            waiting_src: &waiting_src,
            vault_file: &vault_file,
            rules: &rules,
            rules_toml: &rules_toml,
        };
        let mut candidates = candidates.into_iter();
        while let Some(entry) = candidates.next() {
            let name = entry.name.clone();
            let done = self.place_one(&desk, record, entry, &mut added, &mut waiting_hashes);
            let Err(why) = done else { continue };
            // What came in before stays in the copy. This file is tried again in the next turn.
            let settled = settle_placing(path, work, record);
            if record.originals.contains_key(&name) {
                added.added.push(name);
            } else {
                added.not_added.push((name, why.to_string()));
                added.has_new_not_added = true;
            }
            // The entry of this file is still open, and the next one would take its place.
            if let Err(why) = settled {
                let rest = candidates
                    .by_ref()
                    .map(|entry| (entry.name, why.to_string()));
                added.not_added.extend(rest);
            }
        }

        added.added.sort();
        added.waiting.sort();
        added.not_added.sort();
        waiting_hashes.sort();

        if !added.waiting.is_empty() {
            let asked = self
                .build_pending(work, &waiting_src, staging, &rules, &record.vault)
                .and_then(|pending| Ok((waiting_version(&waiting_hashes, &pending)?, pending)));
            match asked {
                Ok((version, pending)) => {
                    added.pending_version = Some(version);
                    added.pending = Some(pending);
                }
                Err(why) => {
                    let waiting = std::mem::take(&mut added.waiting).into_iter();
                    added
                        .not_added
                        .extend(waiting.map(|name| (name, why.to_string())));
                    added.not_added.sort();
                    added.has_new_not_added = true;
                }
            }
        }

        Ok(added)
    }

    /// Brings one file into the copy, or says in `added` why not. An error is about this file alone.
    fn place_one(
        &self,
        desk: &Desk<'_>,
        record: &mut Record,
        entry: Entry,
        added: &mut Added,
        waiting_hashes: &mut Vec<(String, String)>,
    ) -> Result<()> {
        if let Some(remembered) = record.not_added.get(&entry.name).cloned() {
            match files::hash(&entry.path) {
                Ok(now) if now == remembered.hash => {
                    added.not_added.push((entry.name, remembered.why));
                    return Ok(());
                }
                Ok(_) => {}
                Err(_) => {
                    forget_not_added(desk.path, record, &entry.name)?;
                    added
                        .not_added
                        .push((entry.name, "it cannot be read".to_owned()));
                    added.has_new_not_added = true;
                    return Ok(());
                }
            }
        }

        let one_dir = desk.staging.join("one");
        files::remove(&one_dir)?;
        let one_src = one_dir.join("src");
        let one_trial_out = one_dir.join("trial");
        let one_real_out = one_dir.join("real");
        let one_trial_vault = one_dir.join("vault");
        let staged_src = one_src.join(&entry.name);

        match files::copy(&entry.path, &staged_src) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                forget_not_added(desk.path, record, &entry.name)?;
                added
                    .not_added
                    .push((entry.name, "it cannot be read".to_owned()));
                added.has_new_not_added = true;
                return Ok(());
            }
            Err(_) => {
                forget_not_added(desk.path, record, &entry.name)?;
                added
                    .not_added
                    .push((entry.name, "it could not be copied to staging".to_owned()));
                added.has_new_not_added = true;
                return Ok(());
            }
        }
        let original_hash = match files::hash(&staged_src) {
            Ok(hash) => hash,
            Err(_) => {
                forget_not_added(desk.path, record, &entry.name)?;
                added
                    .not_added
                    .push((entry.name, "it cannot be read".to_owned()));
                added.has_new_not_added = true;
                return Ok(());
            }
        };

        let questions = self.questions(&one_src, desk.rules, &record.vault)?;
        if !questions.are_answered() {
            forget_not_added(desk.path, record, &entry.name)?;
            files::copy(&staged_src, &desk.waiting_src.join(&entry.name))?;
            waiting_hashes.push((entry.name.clone(), original_hash));
            added.waiting.push(entry.name);
            return Ok(());
        }
        if questions
            .columns
            .left_out
            .iter()
            .any(|one| one == &entry.name)
        {
            let why = "this file is not copied".to_owned();
            remember_not_added(desk.path, record, &entry.name, &original_hash, &why)?;
            added.not_added.push((entry.name, why));
            added.has_new_not_added = true;
            return Ok(());
        }
        if let Some(refused) = questions.columns.refused.first() {
            remember_not_added(desk.path, record, &entry.name, &original_hash, &refused.why)?;
            added.not_added.push((entry.name, refused.why.clone()));
            added.has_new_not_added = true;
            return Ok(());
        }

        // Trial mask first with a copy of the vault so waiting or colliding files never change
        // the real vault.
        files::copy(desk.vault_file, &one_trial_vault)?;
        let mut trial_vault = Vault::open_to_write(&one_trial_vault, &self.keys)?;
        let trial = mask_one(
            &one_src,
            &one_trial_out,
            desk.rules,
            &mut trial_vault,
            desk.work,
        )?;
        drop(trial_vault);
        match trial {
            MaskOutcome::Waiting => {
                forget_not_added(desk.path, record, &entry.name)?;
                files::copy(&staged_src, &desk.waiting_src.join(&entry.name))?;
                waiting_hashes.push((entry.name.clone(), original_hash));
                added.waiting.push(entry.name);
                return Ok(());
            }
            MaskOutcome::NotAdded(why) => {
                remember_not_added(desk.path, record, &entry.name, &original_hash, &why)?;
                added.not_added.push((entry.name, why));
                added.has_new_not_added = true;
                return Ok(());
            }
            MaskOutcome::Ready(_) => {}
        }

        let mut real_vault = self.open_vault(&record.vault)?;
        let real = mask_one(
            &one_src,
            &one_real_out,
            desk.rules,
            &mut real_vault,
            desk.work,
        )?;
        drop(real_vault);
        let masked = match real {
            MaskOutcome::Waiting => {
                forget_not_added(desk.path, record, &entry.name)?;
                files::copy(&staged_src, &desk.waiting_src.join(&entry.name))?;
                waiting_hashes.push((entry.name.clone(), original_hash));
                added.waiting.push(entry.name);
                return Ok(());
            }
            MaskOutcome::NotAdded(why) => {
                remember_not_added(desk.path, record, &entry.name, &original_hash, &why)?;
                added.not_added.push((entry.name, why));
                added.has_new_not_added = true;
                return Ok(());
            }
            MaskOutcome::Ready(masked) => masked,
        };

        if !ensure_parents(desk.work, &masked.copy)? {
            let why = "something else is in the place of a folder in the copy".to_owned();
            remember_not_added(desk.path, record, &entry.name, &original_hash, &why)?;
            added.not_added.push((entry.name, why));
            added.has_new_not_added = true;
            return Ok(());
        }

        let placing = Placing {
            original: entry.name.clone(),
            original_hash: original_hash.clone(),
            copy: masked.copy.clone(),
            copy_hash: masked.copy_hash,
            rules: desk.rules_toml.clone(),
        };
        save_placing(desk.path, record, placing.clone())?;
        step();

        let target = desk.work.join(&masked.copy);
        match fs::hard_link(&masked.staged, &target) {
            Ok(()) => {
                step();
                let _ = fs::remove_file(&masked.staged);
                step();
                finish_placing(desk.path, record, placing)?;
                step();
                added.added.push(entry.name);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                drop_placing(desk.path, record)?;
                let why = "a file with this name is already in the copy".to_owned();
                remember_not_added(desk.path, record, &entry.name, &original_hash, &why)?;
                added.not_added.push((entry.name, why));
                added.has_new_not_added = true;
            }
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    fn build_pending(
        &self,
        work: &Path,
        waiting_src: &Path,
        staging: &Path,
        rules: &Rules,
        vault_id: &str,
    ) -> Result<Prepared> {
        let questions = self.questions(waiting_src, rules, vault_id)?;
        let trial_vault_path = staging.join("waiting-vault");
        let waiting_masked = staging.join("waiting-masked");
        files::copy(
            &self.vault_folder(vault_id).join("vault"),
            &trial_vault_path,
        )?;
        let mut trial_vault = Vault::open_to_write(&trial_vault_path, &self.keys)?;
        let report = dingo_mask::mask(
            waiting_src,
            &waiting_masked,
            rules,
            &mut trial_vault,
            Existing::Refuse,
        )?;
        fs::create_dir_all(&waiting_masked)?;
        let names = names::list(&waiting_masked, rules, &trial_vault)?;
        Ok(Prepared {
            work: work.to_owned(),
            ready: false,
            names,
            report: report.into(),
            questions,
            vault: vault_id.to_owned(),
        })
    }
}

/// Settles a left `placing` entry by looking at the copy without deleting anything.
/// When the target exists as a regular file with the expected hash, the entry moves into
/// `originals` and `copy`; otherwise the entry is dropped. If saving fails, `record` stays
/// unchanged so the next call settles it.
pub(super) fn settle_placing(path: &Path, work: &Path, record: &mut Record) -> Result<()> {
    let Some(placing) = record.placing.clone() else {
        return Ok(());
    };
    let target = work.join(&placing.copy);
    let matches = match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() => match files::hash(&target) {
            Ok(now) => now == placing.copy_hash,
            Err(err) if err.kind() == ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        },
        Ok(_) => false,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if matches {
        finish_placing(path, record, placing)
    } else {
        drop_placing(path, record)
    }
}

fn save_placing(path: &Path, record: &mut Record, placing: Placing) -> Result<()> {
    let mut next = record.clone();
    next.placing = Some(placing);
    next.save(path)?;
    *record = next;
    Ok(())
}

fn finish_placing(path: &Path, record: &mut Record, placing: Placing) -> Result<()> {
    let mut next = record.clone();
    next.placing = None;
    next.not_added.remove(&placing.original);
    next.originals
        .insert(placing.original, placing.original_hash);
    next.copy.insert(placing.copy, placing.copy_hash);
    next.rules = placing.rules;
    next.save(path)?;
    *record = next;
    Ok(())
}

fn drop_placing(path: &Path, record: &mut Record) -> Result<()> {
    let mut next = record.clone();
    next.placing = None;
    next.save(path)?;
    *record = next;
    Ok(())
}

fn prune_not_added(path: &Path, record: &mut Record, present: &BTreeSet<&str>) -> Result<()> {
    if record
        .not_added
        .keys()
        .all(|name| present.contains(name.as_str()))
    {
        return Ok(());
    }
    let mut next = record.clone();
    next.not_added
        .retain(|name, _| present.contains(name.as_str()));
    next.save(path)?;
    *record = next;
    Ok(())
}

fn remember_not_added(
    path: &Path,
    record: &mut Record,
    name: &str,
    hash: &str,
    why: &str,
) -> Result<()> {
    let entry = NotAdded {
        hash: hash.to_owned(),
        why: why.to_owned(),
    };
    if record.not_added.get(name) == Some(&entry) {
        return Ok(());
    }
    let mut next = record.clone();
    next.not_added.insert(name.to_owned(), entry);
    next.save(path)?;
    *record = next;
    Ok(())
}

fn forget_not_added(path: &Path, record: &mut Record, name: &str) -> Result<()> {
    if !record.not_added.contains_key(name) {
        return Ok(());
    }
    let mut next = record.clone();
    next.not_added.remove(name);
    next.save(path)?;
    *record = next;
    Ok(())
}

/// Masks a single staged file with the given vault (trial or real) and checks whether it can enter
/// the copy.
fn mask_one(
    src_dir: &Path,
    out_dir: &Path,
    rules: &Rules,
    vault: &mut Vault,
    work: &Path,
) -> Result<MaskOutcome> {
    files::remove(out_dir)?;
    let report = dingo_mask::mask(src_dir, out_dir, rules, vault, Existing::Refuse)?;
    if let Some((_, why)) = report.refused.into_iter().next() {
        return Ok(MaskOutcome::NotAdded(why));
    }
    if report.written == 0 {
        return Ok(MaskOutcome::NotAdded("this file was not copied".to_owned()));
    }
    let written = files::walk(out_dir, None)?;
    if written.len() != 1 || !written[0].is_file {
        return Ok(MaskOutcome::NotAdded(
            "it could not be masked safely".to_owned(),
        ));
    }
    let copy_name = written[0].name.clone();
    if !can_place(work, &copy_name) {
        return Ok(MaskOutcome::NotAdded(
            "a file with this name is already in the copy".to_owned(),
        ));
    }
    let names = names::list(out_dir, rules, vault)?;
    if !names.unread.is_empty() {
        return Ok(MaskOutcome::NotAdded(
            "it could not be searched for names".to_owned(),
        ));
    }
    if !names.open.is_empty() {
        return Ok(MaskOutcome::Waiting);
    }
    let copy_hash = files::hash(&written[0].path)?;
    Ok(MaskOutcome::Ready(MaskedOne {
        copy: copy_name,
        copy_hash,
        staged: written[0].path.clone(),
    }))
}

fn waiting_version(waiting: &[(String, String)], pending: &Prepared) -> Result<String> {
    let unconfirmed: Vec<_> = pending.unconfirmed_tables().collect();
    let open_columns: Vec<_> = pending.open_columns().collect();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "waiting": waiting,
        "unconfirmed_tables": unconfirmed,
        "open_columns": open_columns,
        "columns": pending.columns(),
        "names": &pending.names,
    }))
    .map_err(|_| Error::Damaged)?;
    Ok(sha256_hex(&bytes))
}

/// New regular, non-hidden files in `record.folder` (excluding `Dingo sonuçları` and
/// `dingo-mask.toml`), sorted so tables are checked before free text.
fn new_candidates(record: &Record) -> Result<Vec<Entry>> {
    let mut found = Vec::new();
    for entry in files::walk(&record.folder, Some(&record.folder.join(RESULTS)))? {
        if record.originals.contains_key(&entry.name) || !entry.is_file {
            continue;
        }
        if entry.name == RULES_FILE || is_hidden_name(&entry.name) {
            continue;
        }
        found.push(entry);
    }
    found.sort_by_key(|entry| (!is_table(&entry.name), entry.name.clone()));
    Ok(found)
}

fn is_hidden_name(name: &str) -> bool {
    name.split('/').any(|part| part.starts_with(['.', '~']))
}

fn is_table(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".csv") || lower.ends_with(".xlsx")
}

/// Never overwrite or delete anything in the copy, and never walk through a non-directory parent.
fn can_place(work: &Path, name: &str) -> bool {
    if name.is_empty() || files::is_there(&work.join(name)) {
        return false;
    }
    let mut parent = work.to_owned();
    if let Some(dir) = Path::new(name).parent() {
        for part in dir.components() {
            parent.push(part);
            if files::is_there(&parent) && !files::is_folder(&parent) {
                return false;
            }
        }
    }
    true
}

/// Creates missing parent directories one component at a time without following symlinks. Never
/// deletes anything from the copy.
fn ensure_parents(work: &Path, name: &str) -> Result<bool> {
    let Some(dir) = Path::new(name).parent() else {
        return Ok(true);
    };
    let mut abs = work.to_owned();
    for part in dir.components() {
        abs.push(part);
        if files::is_there(&abs) {
            if !files::is_folder(&abs) {
                return Ok(false);
            }
            continue;
        }
        fs::create_dir(&abs)?;
    }
    Ok(true)
}

fn count_files(count: usize) -> String {
    match count {
        1 => "1 new file".to_owned(),
        _ => format!("{count} new files"),
    }
}
