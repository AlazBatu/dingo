//! Private sessions: the agent works on a masked copy of a folder, and its results come back with
//! the real names.
//!
//! Below Dingo's data folder there are two places:
//!
//! - `private/<session>/work` is the masked copy, where the agent works.
//! - `private-vault/` has everything with real names in it: `folders/` a vault and the answers of the
//!   user for each real folder, `sessions/` a record of each session, and `staging/` what is only
//!   there during a call. Only the user can read it, and it is closed for every private session.
//!
//! # The order of the calls
//!
//! 1. [`PrivateWorkspaces::prepare`] makes the copy and says what the user has to answer.
//! 2. [`confirm_headers`](PrivateWorkspaces::confirm_headers),
//!    [`answer_columns`](PrivateWorkspaces::answer_columns),
//!    [`leave_hidden`](PrivateWorkspaces::leave_hidden) and
//!    [`answer_names`](PrivateWorkspaces::answer_names) keep the answers, best in this order. Prepare
//!    again after each, until [`Prepared::ready`].
//! 3. [`PrivateWorkspaces::locked`] before everything that starts in a folder. An error means that
//!    nothing may start. The folders go to
//!    [`PrivateFolders::close`](crate::sandbox::PrivateFolders::close).
//! 4. [`PrivateWorkspaces::results`] after each turn, when the agent has stopped. The engine does it
//!    itself, and keeps what came of it for [`turns`](PrivateWorkspaces::turns).
//! 5. [`PrivateWorkspaces::delete`] with the session.
//!
//! # Real names
//!
//! [`Prepared`], [`Results`], [`Turn`] and [`Lock`] have real names in them. They are for the eyes of the
//! user: do not log them, and do not give them to an agent. Their `Debug` output and every [`Error`]
//! have none.

mod added;
mod files;
mod questions;
mod record;
mod results;
#[cfg(test)]
mod tests;
mod turns;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use dingo_mask::chat::{self, Edit, Masked};
use dingo_mask::columns::{Column, Columns, Table};
use dingo_mask::names::List;
use dingo_mask::{Existing, Rules, Vault};

pub use added::{Added, AddedState};
pub use dingo_mask::{columns, names, KeySource, Report};
pub use record::Stage;
pub use results::Results;
pub use turns::{Brought, Turn};

use crate::config::{resolve_data_dir, user_home_dir};
use crate::process::{lock_file_shared, try_lock_file_exclusive};
use crate::sandbox::PrivateFolders;
use crate::store::SqliteStore;
pub(crate) use files::resolve;
use files::{private_folder, Hashes};
use questions::Questions;
use record::Record;

pub(crate) const COPIES: &str = "private";
const SECRETS: &str = "private-vault";
/// At the end of the name of the file that a turn holds, see [`PrivateWorkspaces::begin_turn`].
const TURN: &str = "turn.lock";
/// The folder for the results, inside the real folder.
pub const RESULTS: &str = "Dingo sonuçları";

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why something was not done. No text here has a name of the user in it.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Private sessions only work on macOS for now: Dingo cannot close a folder for reading on this system.")]
    NotMac,
    #[error("The folder does not exist.")]
    NoFolder,
    #[error("This is your home folder, or your home folder is inside it. Choose a folder with only the files for this work.")]
    HoldsHome,
    #[error("This folder holds Dingo's own data or lies in it. Choose another one.")]
    HoldsDingo,
    #[error("Dingo cannot close this folder for the agent. A file in it has a second name outside (a hard link), a part of it cannot be read, or its Git repository holds Dingo's own data too. Copy the files to a new folder and use that one.")]
    CannotClose,
    #[error("The key file lies in the folder with the vault or in a folder that is masked. Keep it elsewhere.")]
    KeyPlace,
    #[error("This is no name of a session.")]
    BadSession,
    #[error("This session belongs to another folder. Start a new session for this one.")]
    OtherFolder,
    #[error("Dingo is still working on the files of this session.")]
    Busy,
    #[error("This private session already has a chat. Its masked copy stays as it is.")]
    Started,
    #[error("This folder belongs to a private session, but Dingo has no record of it. Nothing may start here.")]
    NoRecord,
    #[error("The record of this private session is damaged. Nothing may start here.")]
    Damaged,
    #[error("This folder has the real names of private sessions. Nothing may start here.")]
    Secret,
    #[error("This path leads to another place than it says. Nothing may start here.")]
    Unclear,
    #[error("The private session is not ready: its copy is not finished, or questions are open.")]
    NotReady,
    #[error("The real folder of this private session was moved, replaced or deleted. Put it back, or start a new session.")]
    Moved,
    #[error("The masked copy of this session is gone.")]
    NoCopy,
    #[error("A finished copy could not be searched for names, so it was deleted.")]
    Unread,
    #[error("The answer is about a table that is not there.")]
    NoTable,
    #[error("Something else is in the place of a folder that Dingo needs.")]
    Place,
    #[error("The agent still works in this session. Wait until it is done, or stop it.")]
    Working,
    /// It says itself what to do.
    #[error("{0}")]
    UnclearEdit(dingo_mask::Error),
    #[error("Masking failed: {0}")]
    Mask(dingo_mask::Error),
    #[error("Dingo could not read or write a file: {0}")]
    Io(#[from] io::Error),
}

impl From<dingo_mask::Error> for Error {
    fn from(why: dingo_mask::Error) -> Self {
        match why {
            dingo_mask::Error::Unclear(_) => Self::UnclearEdit(why),
            _ => Self::Mask(why),
        }
    }
}

/// The private sessions of one data folder.
#[derive(Debug, Clone)]
pub struct PrivateWorkspaces {
    data: PathBuf,
    keys: KeySource,
}

/// The private session that a folder belongs to.
pub(crate) struct Found {
    pub session: String,
    /// An agent may only start while these are closed.
    pub closed: Vec<PathBuf>,
    /// The masked copy.
    pub work: PathBuf,
    /// The data folder with the session.
    pub data: PathBuf,
}

/// Asks [`PrivateWorkspaces::locked`] about `dir` for every data folder that it can belong to:
/// `data`, the one of this process, and each that lies around it, such as that of another profile.
pub(crate) fn find(data: Option<&Path>, dir: &Path) -> Result<Option<Found>> {
    let written = match dir.as_os_str().is_empty() {
        true => std::path::absolute(".")?,
        false => std::path::absolute(dir)?,
    };
    let real = resolve(&written)?;
    let around = written.ancestors().chain(real.ancestors());
    // Also when the vaults are gone.
    let is_data = |dir: &&Path| dir.join(SECRETS).is_dir() || dir.join("state.db").is_file();
    let around = around.filter(is_data);
    let known = [data.map(Path::to_owned), resolve_data_dir().ok()];
    for data in known
        .into_iter()
        .flatten()
        .chain(around.map(Path::to_owned))
    {
        let all = PrivateWorkspaces::new(&data);
        if let Lock::Private { session, closed } = all.locked(&written)? {
            let work = all.work(&session);
            return Ok(Some(Found {
                session,
                closed,
                work,
                data,
            }));
        }
    }
    Ok(None)
}

/// Whether `path` surely belongs to no private session, so that something may read it that does not
/// close the real files.
#[must_use]
pub fn is_apart(data: &Path, path: &Path) -> bool {
    matches!(find(Some(data), path), Ok(None))
}

/// Whether a folder belongs to a private session.
#[derive(Clone, PartialEq, Eq)]
#[must_use]
pub enum Lock {
    NotPrivate,
    /// An agent may only start here while `closed` is closed.
    Private {
        session: String,
        closed: Vec<PathBuf>,
    },
}

impl fmt::Debug for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPrivate => f.write_str("NotPrivate"),
            Self::Private { session, .. } => f
                .debug_struct("Private")
                .field("session", session)
                .finish_non_exhaustive(),
        }
    }
}

/// A new copy, and what the user has to know and to answer.
#[derive(Clone)]
pub struct Prepared {
    /// The masked copy. While tables have open questions it is a trial with pseudonyms of its own.
    pub work: PathBuf,
    /// Whether nothing is open, so that an agent may start.
    pub ready: bool,
    /// What the copy still has that can be a name. `open` has the unanswered ones.
    pub names: List,
    /// What was copied and what was not, and why.
    pub report: std::sync::Arc<Report>,
    questions: Questions,
    vault: String,
}

impl Prepared {
    /// Every table and column of the real folder, with examples.
    pub fn columns(&self) -> &Columns {
        &self.questions.columns
    }

    /// Tables whose header row the user has to confirm first.
    pub fn unconfirmed_tables(&self) -> impl Iterator<Item = &Table> {
        self.questions.unconfirmed()
    }

    /// The columns that the user has not answered yet.
    pub fn open_columns(&self) -> impl Iterator<Item = &Column> {
        self.questions.open_columns()
    }
}

impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared")
            .field("ready", &self.ready)
            .field("written", &self.report.written)
            .finish_non_exhaustive()
    }
}

impl PrivateWorkspaces {
    /// Keeps the keys of the vaults in the key store of the system.
    /// Unless this process has named another place with [`with_keys`](Self::with_keys).
    pub fn new(data_dir: &Path) -> Self {
        let chosen = chosen_keys().get(data_dir).cloned();
        Self {
            data: data_dir.to_owned(),
            keys: chosen.unwrap_or(KeySource::System),
        }
    }

    /// The same with another place for the key, for tests. This process then uses it everywhere for
    /// this data folder. A key file may not lie near the vaults.
    pub fn with_keys(data_dir: &Path, keys: KeySource) -> Self {
        chosen_keys().insert(data_dir.to_owned(), keys.clone());
        Self {
            data: data_dir.to_owned(),
            keys,
        }
    }

    /// Makes the masked copy of `folder` for `session`, from the start each time while the session
    /// has not started a chat: an older copy of the session goes, with everything an agent did in
    /// it. Once a chat was accepted, the copy stays and this refuses. Without an `Ok` there is no
    /// copy that [`locked`](Self::locked) lets an agent use.
    pub fn prepare(&self, session: &str, folder: &Path) -> Result<Prepared> {
        if !cfg!(target_os = "macos") {
            return Err(Error::NotMac);
        }
        let folder = self.check_folder(folder)?;
        let path = self.record_path(session)?;
        let _busy = Busy::with(&path)?;
        self.prepare_while_busy(session, &folder)
    }

    /// Same as [`prepare`](Self::prepare), for the start of the first chat. Keeps the session locked
    /// for a start until the returned [`StartLock`] drops, and refuses when a chat already exists.
    pub fn prepare_to_start(&self, session: &str, folder: &Path) -> Result<(Prepared, StartLock)> {
        if !cfg!(target_os = "macos") {
            return Err(Error::NotMac);
        }
        let folder = self.check_folder(folder)?;
        let path = self.record_path(session)?;
        let _busy = Busy::with(&path)?;
        let prepared = self.prepare_while_busy(session, &folder)?;
        let starting = Starting::with(&path)?;
        Ok((
            prepared,
            StartLock {
                _starting: starting,
                record: path,
                started: self.started_path(session)?,
                session: session.to_owned(),
            },
        ))
    }

    fn prepare_while_busy(&self, session: &str, folder: &Path) -> Result<Prepared> {
        let path = self.record_path(session)?;
        if Starting::is_held(&path) {
            return Err(Error::Busy);
        }
        self.check_key(folder)?;
        let old = Record::find(&path, session)?;
        let is_new = old.is_none();
        if old.is_some_and(|old| old.folder != *folder) {
            return Err(Error::OtherFolder);
        }
        if self.has_chat(session)? {
            return Err(Error::Started);
        }
        for place in ["", "folders", "sessions", "staging"] {
            private_folder(&self.data.join(SECRETS).join(place))?;
        }
        private_folder(&self.data.join(COPIES))?;

        // From here on the session is locked, until the copy is finished.
        let mut record = Record::new(session, folder)?;
        record.save(&path)?;
        step();
        self.clear(session)?;
        let made = self.make_copy(session, &mut record).and_then(|made| {
            files::remove(&self.staging(session))?;
            step();
            record.save(&path)?;
            Ok(made)
        });
        // When this fails too, the record still says that the copy is not finished.
        if made.is_err() && self.clear(session).is_ok() && is_new {
            let _ = files::remove(&path);
        }
        made
    }

    /// Whether `session` already has a chat or a start that was accepted. Then its masked copy must
    /// not be replaced or deleted.
    pub fn has_chat(&self, session: &str) -> Result<bool> {
        if files::is_there(&self.started_path(session)?) {
            return Ok(true);
        }
        let database = self.data.join("state.db");
        if !database.is_file() {
            return Ok(false);
        }
        let store = SqliteStore::open(&database)
            .map_err(|err| Error::Io(io::Error::other(err.to_string())))?;
        let roots = store
            .project_roots()
            .map_err(|err| Error::Io(io::Error::other(err.to_string())))?;
        for root in roots {
            match self.session_at(&root) {
                Ok(Some(found)) if found == session => return Ok(true),
                Ok(_) => {}
                Err(why) => return Err(why),
            }
        }
        Ok(false)
    }

    fn make_copy(&self, session: &str, record: &mut Record) -> Result<Prepared> {
        let work = self.work(session);
        private_folder(&self.data.join(COPIES).join(session))?;
        private_folder(&work)?;
        self.check_closing(&record.folder, &work)?;

        let source = self.staging(session).join("source");
        private_folder(&self.staging(session))?;
        snapshot(&record.folder, &source)?;
        step();
        let mut own_vault = self.open_vault(&record.vault)?;
        let mut trial_vault;
        let mut vault = &mut own_vault;
        step();
        let rules = self.rules(&record.vault)?;
        let questions = self.questions(&source, &rules, &record.vault)?;
        record.rules = rules.to_toml()?;
        record.originals = originals(&source, &questions)?;

        // The first label of a value stays, so the vault must not learn a person as something
        // unknown before the user has said what the column holds. A trial copy has its own vault.
        if !questions.are_answered() {
            let trial = self.staging(session).join("vault");
            files::copy(&self.vault_folder(&record.vault).join("vault"), &trial)?;
            trial_vault = Vault::open_to_write(&trial, &self.keys)?;
            vault = &mut trial_vault;
        }
        let report = dingo_mask::mask(&source, &work, &rules, vault, Existing::Refuse)?;
        step();
        let names = names::list(&work, &rules, vault)?;
        if !names.unread.is_empty() {
            return Err(Error::Unread);
        }
        for file in files::walk(&work, None)? {
            record.copy.insert(file.name, files::hash(&file.path)?);
        }
        let ready = questions.is_ready(&names);
        record.stage = if ready { Stage::Ready } else { Stage::Asking };
        Ok(Prepared {
            work,
            ready,
            names,
            report: report.into(),
            questions,
            vault: record.vault.clone(),
        })
    }

    /// Whether `work_dir` belongs to a private session, and what has to be closed there. Everything
    /// that is not sure is an error, and then nothing may start: a private session never runs open.
    pub fn locked(&self, work_dir: &Path) -> Result<Lock> {
        let secret = self.below(SECRETS, work_dir)?;
        if secret.written.is_some() || secret.real.is_some() {
            return Err(Error::Secret);
        }
        let below = self.below(COPIES, work_dir)?;
        let Some(real) = &below.real else {
            let is_apart = below.written.is_none();
            return is_apart.then_some(Lock::NotPrivate).ok_or(Error::Unclear);
        };
        // Only where the path really leads says which session it is. Through `..` or a link it can
        // name another one, and then whoever uses it may mean that one.
        let session = real.components().next();
        if below
            .written
            .is_some_and(|written| written.components().next() != session)
        {
            return Err(Error::Unclear);
        }
        let session = session.ok_or(Error::NoRecord)?;
        let session = session.as_os_str().to_str().ok_or(Error::NoRecord)?;
        let record = Record::read(&self.record_path(session)?, session)?;
        record.check_usable()?;
        Ok(Lock::Private {
            session: session.to_owned(),
            closed: vec![record.folder, self.data.join(SECRETS)],
        })
    }

    /// The session that `work_dir` lies in, also when it can no longer be used. The path alone says
    /// it, so this is no leave to start anything there. An error means that it leads to the copies
    /// and nobody can say to which. A broken path elsewhere belongs to no session.
    pub fn session_at(&self, work_dir: &Path) -> Result<Option<String>> {
        let below = match self.below(COPIES, work_dir) {
            Err(_) if !files::leads_into(work_dir, &self.data.join(COPIES)) => return Ok(None),
            below => below?,
        };
        let first = |path: &PathBuf| Some(path.components().next()?.as_os_str().to_owned());
        let session = below.real.as_ref().and_then(first);
        // As in `locked`: the data folder itself can be reached through a link.
        if below.written.is_some() && below.written.as_ref().and_then(first) != session {
            return Err(Error::Unclear);
        }
        let Some(session) = session else {
            return Ok(None);
        };
        let session = session.into_string().map_err(|_| Error::BadSession)?;
        self.record_path(&session)?;
        Ok(Some(session))
    }

    /// Gives `texts` of the user the pseudonyms of the copy, or none of them. The vault is opened
    /// once for all.
    pub(crate) fn mask(&self, session: &str, texts: &[&str]) -> Result<Vec<Masked>> {
        self.with_vault(session, |rules, vault| {
            let masked = texts.iter().map(|text| chat::mask(text, rules, vault));
            masked.collect()
        })
    }

    /// The same for a file of the copy that the user has changed.
    pub(crate) fn mask_edit(&self, session: &str, edit: &Edit<'_>) -> Result<Masked> {
        self.with_vault(session, |rules, vault| chat::mask_edit(edit, rules, vault))
    }

    fn with_vault<T>(
        &self,
        session: &str,
        mask: impl FnOnce(&Rules, &mut Vault) -> dingo_mask::Result<T>,
    ) -> Result<T> {
        let record = Record::read(&self.record_path(session)?, session)?;
        let rules = Rules::parse(&record.rules)?;
        let vault = self.vault_folder(&record.vault).join("vault");
        let mut vault = Vault::open_to_write(&vault, &self.keys)?;
        Ok(mask(&rules, &mut vault)?)
    }

    /// Where the vault of `session` lies.
    pub(crate) fn vault_path(&self, session: &str) -> Result<PathBuf> {
        let record = Record::read(&self.record_path(session)?, session)?;
        Ok(self.vault_folder(&record.vault).join("vault"))
    }

    /// Opens the vault at `path` to read it.
    pub(crate) fn read_vault(&self, path: &Path) -> Result<Vault> {
        Ok(Vault::open(path, &self.keys)?)
    }

    /// The file in the copy of `session` whose path inside of it looks like `shown` with the real
    /// names, as `turn_back` gives them.
    pub(crate) fn file_shown_as(
        &self,
        session: &str,
        shown: &Path,
        turn_back: impl Fn(&str) -> String,
    ) -> Option<PathBuf> {
        let work = self.work(session);
        let real = files::resolve(&work).ok()?;
        let inside = shown.strip_prefix(&work).or(shown.strip_prefix(&real));
        let shown = inside.unwrap_or(shown);
        let mut files = files::walk(&work, None).ok()?.into_iter();
        let found = files.find(|file| Path::new(&turn_back(&file.name)) == shown)?;
        Some(found.path)
    }

    /// How far `session` is, or nothing when it is no private session.
    pub fn stage(&self, session: &str) -> Result<Option<Stage>> {
        let record = Record::find(&self.record_path(session)?, session)?;
        Ok(record.map(|record| record.stage))
    }

    /// The real folder of `session`.
    pub(crate) fn folder(&self, session: &str) -> Result<PathBuf> {
        let record = Record::read(&self.record_path(session)?, session)?;
        Ok(record.folder)
    }

    /// Whether parts of `session` remain after its record is gone: its copy, its staging folder,
    /// its turns or the marks of a turn or a start. An interrupted delete can be finished from
    /// these.
    pub fn has_leftovers(&self, session: &str) -> Result<bool> {
        let path = self.record_path(session)?;
        let parts = [
            self.data.join(COPIES).join(session),
            self.staging(session),
            self.turns_path(session)?,
            path.with_extension(TURN),
            self.started_path(session)?,
        ];
        Ok(parts.iter().any(|part| files::is_there(part)))
    }

    /// Deletes the copy and the record of `session`. The results, the vault and the answers stay.
    /// After an error or a crash the session is locked, and this can be called again.
    pub fn delete(&self, session: &str) -> Result<()> {
        let path = self.record_path(session)?;
        let _busy = Busy::with(&path)?;
        if Starting::is_held(&path) {
            return Err(Error::Busy);
        }
        self.delete_while_busy(session, &path)
    }

    /// Deletes a prepared session that has no chat yet. Also finishes a delete whose record was
    /// removed before its copy. Refuses while a chat or a start protects the copy, and when
    /// neither a record nor a leftover exists.
    pub fn delete_prepared(&self, session: &str) -> Result<()> {
        let path = self.record_path(session)?;
        let _busy = Busy::with(&path)?;
        if Starting::is_held(&path) {
            return Err(Error::Busy);
        }
        let known = Record::find(&path, session)?.is_some();
        if !known && !self.has_leftovers(session)? {
            return Err(Error::NoRecord);
        }
        if self.has_chat(session)? {
            return Err(Error::Started);
        }
        self.delete_while_busy(session, &path)
    }

    fn delete_while_busy(&self, session: &str, path: &Path) -> Result<()> {
        // First, so that nothing starts in the rest of a copy.
        files::remove(path)?;
        step();
        files::remove(&self.turns_path(session)?)?;
        files::remove(&path.with_extension(TURN))?;
        files::remove(&self.started_path(session)?)?;
        self.clear(session)
    }

    /// While the file is open, a turn works in the copy of `session`, for every process. Several can,
    /// since a fork has the same copy. Waits while somebody reads the results.
    pub(crate) fn begin_turn(&self, session: &str) -> Result<fs::File> {
        let file = self.turn_file(session)?;
        lock_file_shared(&file)?;
        Ok(file)
    }

    /// While the file is open, no turn begins in the copy of `session`. An error when one works
    /// there.
    pub(crate) fn stop_turns(&self, session: &str) -> Result<fs::File> {
        let file = self.turn_file(session)?;
        // A turn says that it is over a moment before it lets go.
        for _ in 0..20 {
            if try_lock_file_exclusive(&file)? {
                return Ok(file);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(Error::Working)
    }

    fn turn_file(&self, session: &str) -> Result<fs::File> {
        let record = self.record_path(session)?;
        if !files::is_there(&record) {
            return Err(Error::NoRecord);
        }
        let path = record.with_extension(TURN);
        let mut options = fs::OpenOptions::new();
        Ok(options
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?)
    }

    /// Deletes the copy and what a call was working on.
    fn clear(&self, session: &str) -> Result<()> {
        for place in [COPIES, SECRETS] {
            let place = self.data.join(place);
            if files::is_there(&place) && !files::is_folder(&place) {
                return Err(Error::Place);
            }
        }
        files::remove(&self.staging(session))?;
        step();
        Ok(files::remove(&self.data.join(COPIES).join(session))?)
    }

    /// The real path of `folder`, when a private session can work with it.
    fn check_folder(&self, folder: &Path) -> Result<PathBuf> {
        let real = fs::canonicalize(folder).ok().filter(|real| real.is_dir());
        let real = real.ok_or(Error::NoFolder)?;
        let home = user_home_dir().map(|home| files::resolve(&home));
        if let Some(home) = home.transpose()? {
            if files::inside(&home, &real).is_some() {
                return Err(Error::HoldsHome);
            }
        }
        // Another profile has its data beside this one.
        for data in [Some(self.data.clone()), resolve_data_dir().ok()] {
            let Some(data) = data else { continue };
            let data = files::resolve(&data)?;
            let is_apart =
                files::inside(&data, &real).is_none() && files::inside(&real, &data).is_none();
            if !is_apart {
                return Err(Error::HoldsDingo);
            }
        }
        Ok(real)
    }

    fn check_key(&self, folder: &Path) -> Result<()> {
        let KeySource::File(key) = &self.keys else {
            return Ok(());
        };
        let key = files::resolve(key)?;
        let data = files::resolve(&self.data)?;
        for place in [folder, &data.join(SECRETS), &data.join(COPIES)] {
            if files::inside(&key, place).is_some() {
                return Err(Error::KeyPlace);
            }
        }
        Ok(())
    }

    /// Whether the folder can be closed for a session in `work`. Better now than after the
    /// questions. The reason would have the name of a file in it.
    fn check_closing(&self, folder: &Path, work: &Path) -> Result<()> {
        let closed = PrivateFolders::close(&[folder.to_owned(), self.data.join(SECRETS)]);
        let checked = closed.and_then(|closed| closed.check_session(&[work]));
        checked.map_err(|_| Error::CannotClose)
    }

    /// Where `path` lies below one of the two places.
    fn below(&self, place: &str, path: &Path) -> Result<Below> {
        let place = self.data.join(place);
        let written = std::path::absolute(path)?;
        let written = written.strip_prefix(std::path::absolute(&place)?);
        Ok(Below {
            written: written.ok().map(Path::to_owned),
            real: files::inside(&files::resolve(path)?, &files::resolve(&place)?),
        })
    }

    fn work(&self, session: &str) -> PathBuf {
        self.data.join(COPIES).join(session).join("work")
    }

    fn staging(&self, session: &str) -> PathBuf {
        self.data.join(SECRETS).join("staging").join(session)
    }

    /// The name of a session becomes a part of paths, so every call goes through here.
    fn record_path(&self, session: &str) -> Result<PathBuf> {
        let fits = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if session.is_empty() || session.len() > 64 || !session.bytes().all(fits) {
            return Err(Error::BadSession);
        }
        let sessions = self.data.join(SECRETS).join("sessions");
        Ok(sessions.join(format!("{session}.json")))
    }

    /// Says that a first chat of `session` was accepted, even before its run is on record.
    fn started_path(&self, session: &str) -> Result<PathBuf> {
        Ok(self.record_path(session)?.with_extension("started"))
    }

    fn vault_folder(&self, vault: &str) -> PathBuf {
        self.data.join(SECRETS).join("folders").join(vault)
    }

    /// Opens the vault of a folder, or makes it. While it is open no other session on the folder
    /// changes the vault, the rules, the settings or the results.
    fn open_vault(&self, vault: &str) -> Result<Vault> {
        let folder = self.vault_folder(vault);
        private_folder(&folder)?;
        let path = folder.join("vault");
        if !files::is_there(&path) {
            match Vault::create(&path, &self.keys) {
                Err(dingo_mask::Error::VaultExists) => {}
                made => return Ok(made?),
            }
        }
        Ok(Vault::open_to_write(&path, &self.keys)?)
    }
}

/// Keeps the first start of a session apart from every other call, and records once it was
/// accepted.
pub struct StartLock {
    _starting: Starting,
    record: PathBuf,
    started: PathBuf,
    session: String,
}

impl StartLock {
    /// Keeps the copy from now on, before the start is sent. A lost answer, a timeout or a crash
    /// then leaves the copy protected instead of free for another start or a delete.
    pub fn mark_started(&self) -> Result<()> {
        Record::read(&self.record, &self.session)?;
        Ok(crate::trust::write_atomic(&self.started, &[])?)
    }

    /// Takes the protection of [`mark_started`](Self::mark_started) back, only when the start
    /// was definitely refused or never left Dingo. A run on record keeps the session protected.
    pub fn clear_started(&self) -> Result<()> {
        Record::read(&self.record, &self.session)?;
        Ok(files::remove(&self.started)?)
    }
}

/// The path inside of a place, or nothing where it lies elsewhere.
struct Below {
    /// As it is written, with every `..` and link in it.
    written: Option<PathBuf>,
    /// Where it leads.
    real: Option<PathBuf>,
}

/// Copies the real folder without the results of earlier sessions, which `dingo-mask` cannot leave
/// out. So the fingerprint is also surely of what is masked. What is no readable file gets a
/// stand-in, so that the report names it.
fn snapshot(folder: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in files::walk(folder, Some(&folder.join(RESULTS)))? {
        let to = to.join(&entry.name);
        let copied = entry.is_file.then(|| files::copy(&entry.path, &to));
        match copied {
            Some(Ok(())) => {}
            Some(Err(err)) if err.kind() != ErrorKind::PermissionDenied => return Err(err.into()),
            _ => files::stand_in(&to)?,
        }
    }
    Ok(())
}

/// The fingerprint of the files that masking takes.
fn originals(source: &Path, questions: &Questions) -> Result<Hashes> {
    let not_taken = questions.not_taken();
    let mut hashes = Hashes::new();
    for entry in files::walk(source, None)? {
        if entry.is_file && !not_taken.contains(&entry.name) {
            hashes.insert(entry.name, files::hash(&entry.path)?);
        }
    }
    Ok(hashes)
}

/// The places for keys that this process has named, by data folder.
fn chosen_keys() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, KeySource>> {
    static CHOSEN: Mutex<BTreeMap<PathBuf, KeySource>> = Mutex::new(BTreeMap::new());
    CHOSEN.lock().unwrap_or_else(|err| err.into_inner())
}

/// Keeps a second call of this process away from a session while one works on its files.
struct Busy(PathBuf);

static BUSY: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

impl Busy {
    fn with(record: &Path) -> Result<Self> {
        let mut busy = BUSY.lock().unwrap_or_else(|err| err.into_inner());
        let is_free = busy.insert(record.to_owned());
        is_free.then(|| Self(record.to_owned())).ok_or(Error::Busy)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut busy = BUSY.lock().unwrap_or_else(|err| err.into_inner());
        busy.remove(&self.0);
    }
}

/// Keeps a session locked from the preparation before its first start until the daemon answers.
struct Starting(PathBuf);

static STARTING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

impl Starting {
    fn with(record: &Path) -> Result<Self> {
        let mut starting = STARTING.lock().unwrap_or_else(|err| err.into_inner());
        let is_free = starting.insert(record.to_owned());
        is_free.then(|| Self(record.to_owned())).ok_or(Error::Busy)
    }

    fn is_held(record: &Path) -> bool {
        let starting = STARTING.lock().unwrap_or_else(|err| err.into_inner());
        starting.contains(record)
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let mut starting = STARTING.lock().unwrap_or_else(|err| err.into_inner());
        starting.remove(&self.0);
    }
}

/// A place where a test stops the work, as a crash would.
fn step() {
    #[cfg(test)]
    tests::step();
}
