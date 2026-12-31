//! New files placed in the real folder after a private session has already started a chat.
//!
//! Nothing enters the copy unless every header is confirmed, every column is answered, no possible
//! name is left open, and no file with that masked name already exists in the copy. Real files that
//! changed since they were copied are only reported, never copied again.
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

use super::files::{self, Entry, NEW};
use super::record::{AddingFile, Record};
use super::results::changed_originals;
use super::{private_folder, step, Busy, Error, Prepared, PrivateWorkspaces, Result, RESULTS};

/// What happened when checking the real folder for files added after the copy was made.
#[derive(Clone, Default)]
pub struct Added {
    /// Real relative paths of new files moved into the masked copy during this call.
    pub added: Vec<String>,
    /// Real relative paths of new files kept out until their open questions are answered.
    pub waiting: Vec<String>,
    /// Real relative paths of new files that were not added (for example, a file with the same
    /// name already exists in the copy, or masking refused the file), and why without real names.
    pub not_added: Vec<(String, String)>,
    /// Real files from `originals` that were changed, moved or deleted since they were copied.
    pub changed_originals: Vec<String>,
    /// Open questions for `waiting`, in the same form as [`Prepared`] so the existing answer calls
    /// work without making the copy anew. The files in `waiting` are not in `work` yet.
    pub pending: Option<Prepared>,
}

impl fmt::Debug for Added {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Added")
            .field("added", &self.added.len())
            .field("waiting", &self.waiting.len())
            .field("not_added", &self.not_added.len())
            .field("changed_originals", &self.changed_originals.len())
            .field("pending", &self.pending.is_some())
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
        write!(f, "{}", parts.join("; "))
    }
}

struct Staged {
    original: String,
    original_hash: String,
    copy: String,
    copy_hash: String,
    staged: PathBuf,
}

impl PrivateWorkspaces {
    /// Looks for files in the real folder that were not in `originals`, masks ready ones in
    /// staging using this folder's vault and rules, and moves them into the copy without
    /// overwriting or deleting anything. Files with open questions stay out and are returned in
    /// [`Added::waiting`] with [`Added::pending`].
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

        // Finish or roll back any commit interrupted by a crash before scanning again.
        self.reconcile_adding(&path, &work, &mut record)?;

        let changed = changed_originals(&record);
        let candidates = new_candidates(&record)?;
        if candidates.is_empty() {
            return Ok(Added {
                changed_originals: changed,
                ..Added::default()
            });
        }

        let staging = self.staging(session);
        files::remove(&staging)?;
        private_folder(&staging)?;
        let done = self.stage_and_commit(session, &path, &work, &mut record, candidates, changed);
        let _ = files::remove(&staging);
        done
    }

    fn reconcile_adding(&self, path: &Path, work: &Path, record: &mut Record) -> Result<()> {
        let stale_temp = work.join(NEW);
        if files::is_there(&stale_temp) {
            let _ = files::remove(&stale_temp);
        }
        if record.adding.is_empty() {
            return Ok(());
        }
        for one in std::mem::take(&mut record.adding) {
            let target = work.join(&one.copy);
            let landed = fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file())
                && files::hash(&target).is_ok_and(|now| now == one.copy_hash);
            if landed {
                record.originals.insert(one.original, one.original_hash);
                record.copy.insert(one.copy, one.copy_hash);
            }
        }
        record.save(path)
    }

    fn stage_and_commit(
        &self,
        session: &str,
        path: &Path,
        work: &Path,
        record: &mut Record,
        candidates: Vec<Entry>,
        changed: Vec<String>,
    ) -> Result<Added> {
        let staging = self.staging(session);
        let waiting_src = staging.join("waiting-src");
        let commit_root = staging.join("commit");
        let rules = self.rules(&record.vault)?;
        let vault_file = self.vault_folder(&record.vault).join("vault");

        let mut added = Added {
            changed_originals: changed,
            ..Added::default()
        };
        let mut accepted: Vec<Staged> = Vec::new();
        let mut planned: BTreeSet<String> = BTreeSet::new();

        for entry in candidates {
            let one_dir = staging.join("one");
            files::remove(&one_dir)?;
            let one_src = one_dir.join("src");
            let one_masked = one_dir.join("masked");
            let one_trial_vault = one_dir.join("vault");
            let staged_src = one_src.join(&entry.name);

            match files::copy(&entry.path, &staged_src) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    added
                        .not_added
                        .push((entry.name, "it cannot be read".to_owned()));
                    continue;
                }
                Err(_) => {
                    added
                        .not_added
                        .push((entry.name, "it could not be copied to staging".to_owned()));
                    continue;
                }
            }
            let original_hash = match files::hash(&staged_src) {
                Ok(hash) => hash,
                Err(_) => {
                    added
                        .not_added
                        .push((entry.name, "it cannot be read".to_owned()));
                    continue;
                }
            };

            let questions = self.questions(&one_src, &rules, &record.vault)?;
            if !questions.are_answered() {
                files::copy(&staged_src, &waiting_src.join(&entry.name))?;
                added.waiting.push(entry.name);
                continue;
            }
            if questions
                .columns
                .left_out
                .iter()
                .any(|one| one == &entry.name)
            {
                added
                    .not_added
                    .push((entry.name, "this file is not copied".to_owned()));
                continue;
            }
            if let Some(refused) = questions.columns.refused.first() {
                added.not_added.push((entry.name, refused.why.clone()));
                continue;
            }

            // Trial mask with a copy of the vault first so waiting or colliding files never mutate
            // the real vault.
            files::copy(&vault_file, &one_trial_vault)?;
            let mut trial_vault = Vault::open_to_write(&one_trial_vault, &self.keys)?;
            let report = dingo_mask::mask(
                &one_src,
                &one_masked,
                &rules,
                &mut trial_vault,
                Existing::Refuse,
            )?;
            if let Some((_, why)) = report.refused.into_iter().next() {
                added.not_added.push((entry.name, why));
                continue;
            }
            if report.written == 0 {
                added
                    .not_added
                    .push((entry.name, "this file was not copied".to_owned()));
                continue;
            }
            let trial_written = files::walk(&one_masked, None)?;
            if trial_written.len() != 1 || !trial_written[0].is_file {
                added
                    .not_added
                    .push((entry.name, "it could not be masked safely".to_owned()));
                continue;
            }
            if !can_place(work, &trial_written[0].name, &planned) {
                added.not_added.push((
                    entry.name,
                    "a file with this name is already in the copy".to_owned(),
                ));
                continue;
            }
            let names = names::list(&one_masked, &rules, &trial_vault)?;
            if !names.unread.is_empty() {
                added
                    .not_added
                    .push((entry.name, "it could not be searched for names".to_owned()));
                continue;
            }
            if !names.open.is_empty() {
                files::copy(&staged_src, &waiting_src.join(&entry.name))?;
                added.waiting.push(entry.name);
                continue;
            }
            drop(trial_vault);

            // Safe to mask with the real vault so known names keep the exact same codes.
            let commit_dir = commit_root.join(accepted.len().to_string());
            let mut real_vault = self.open_vault(&record.vault)?;
            let report = dingo_mask::mask(
                &one_src,
                &commit_dir,
                &rules,
                &mut real_vault,
                Existing::Refuse,
            )?;
            if let Some((_, why)) = report.refused.into_iter().next() {
                added.not_added.push((entry.name, why));
                continue;
            }
            if report.written == 0 {
                added
                    .not_added
                    .push((entry.name, "this file was not copied".to_owned()));
                continue;
            }
            let names = names::list(&commit_dir, &rules, &real_vault)?;
            if !names.unread.is_empty() {
                added
                    .not_added
                    .push((entry.name, "it could not be searched for names".to_owned()));
                continue;
            }
            if !names.open.is_empty() {
                files::copy(&staged_src, &waiting_src.join(&entry.name))?;
                added.waiting.push(entry.name);
                continue;
            }
            let written = files::walk(&commit_dir, None)?;
            if written.len() != 1 || !written[0].is_file {
                added
                    .not_added
                    .push((entry.name, "it could not be masked safely".to_owned()));
                continue;
            }
            let copy_name = written[0].name.clone();
            if !can_place(work, &copy_name, &planned) {
                added.not_added.push((
                    entry.name,
                    "a file with this name is already in the copy".to_owned(),
                ));
                continue;
            }
            let copy_hash = files::hash(&written[0].path)?;
            planned.insert(copy_name.clone());
            accepted.push(Staged {
                original: entry.name,
                original_hash,
                copy: copy_name,
                copy_hash,
                staged: written[0].path.clone(),
            });
        }

        if !added.waiting.is_empty() {
            added.pending =
                Some(self.build_pending(work, &waiting_src, &staging, &rules, &record.vault)?);
        }

        step();
        if !accepted.is_empty() {
            record.adding = accepted
                .iter()
                .map(|one| AddingFile {
                    original: one.original.clone(),
                    original_hash: one.original_hash.clone(),
                    copy: one.copy.clone(),
                    copy_hash: one.copy_hash.clone(),
                })
                .collect();
            record.rules = rules.to_toml()?;
            record.save(path)?;
            step();

            for one in &accepted {
                if !can_place(work, &one.copy, &BTreeSet::new()) {
                    added.not_added.push((
                        one.original.clone(),
                        "a file with this name is already in the copy".to_owned(),
                    ));
                    continue;
                }
                let target = work.join(&one.copy);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                files::publish(&one.staged, &work.join(NEW), &target)?;
                step();
            }

            let mut promoted = Vec::new();
            for one in std::mem::take(&mut record.adding) {
                let target = work.join(&one.copy);
                let landed = fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file())
                    && files::hash(&target).is_ok_and(|now| now == one.copy_hash);
                if landed {
                    promoted.push(one.original.clone());
                    record.originals.insert(one.original, one.original_hash);
                    record.copy.insert(one.copy, one.copy_hash);
                }
            }
            record.save(path)?;
            step();
            added.added = promoted;
        }

        added.added.sort();
        added.waiting.sort();
        added.not_added.sort();
        Ok(added)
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
fn can_place(work: &Path, name: &str, planned: &BTreeSet<String>) -> bool {
    if name.is_empty() || name == NEW || planned.contains(name) {
        return false;
    }
    if files::is_there(&work.join(name)) {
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

fn count_files(count: usize) -> String {
    match count {
        1 => "1 new file".to_owned(),
        _ => format!("{count} new files"),
    }
}
