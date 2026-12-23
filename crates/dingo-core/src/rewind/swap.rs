//! Swaps files of a work tree so that a process can die at any moment.
//!
//! Everything an undo is about to do is written to a [`Journal`] in the git directory first.
//! Until the undo is committed, the journal says how to take it back; after that, how to clean
//! up. [`settle`] does whichever is left when a process died, and nothing when none did.
//!
//! A replaced file changes places with the new one in a single step, so its path always holds
//! either the old or the new content. What is found on disk decides about every step, never
//! what should be there: a file that is not the one Dingo looked at or placed is left alone.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::changes::git_path;
use super::git::{ancestors, to_path, Git, RepoPath, Stamp};
use super::live_turns::LiveTurns;
use super::undo::{listed, TRASH_PREFIX};
use crate::process::{lock_file_exclusive, try_lock_file_exclusive};
use crate::trust::printable;
use crate::workspace::{open_git_lock, WorkspaceError, MERGE_LOCK};

const PREFIX: &str = "dingo-rewind-";
const JOURNAL: &str = "journal.json";
/// Raise it when the meaning of a [`Journal`] changes.
const JOURNAL_VERSION: u32 = 1;
/// Exists once the undo is done and only the cleanup is left.
const COMMITTED: &str = "committed";
/// Takes the place of the index when the undo is committed.
const NEW_INDEX: &str = "index";

/// One file to take away, replace, or create.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Swap {
    pub path: RepoPath,
    /// The file that is there now. A directory in the way counts as nothing.
    pub old: Option<Stamp>,
    /// The file prepared to take its place, see [`Undo::incoming`].
    pub new: Option<Stamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BranchMove {
    pub reference: String,
    pub from: String,
    pub to: String,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    swaps: Vec<Swap>,
    /// Directories made for new files, outer ones first.
    new_dirs: Vec<RepoPath>,
    branch: Option<BranchMove>,
    /// Ref that keeps the replaced files.
    trash: Option<String>,
}

/// An undo under way, or one that a process left behind.
///
/// Requires the locks of [`super::undo::LockedWorkTree`] for as long as it exists.
pub(super) struct Undo<'a> {
    root: &'a Path,
    /// Holds the journal and the new index.
    dir: PathBuf,
    /// Holds the files on their way in and out. On the file system of the work tree, so that
    /// a rename can move them.
    files: PathBuf,
    journal: Journal,
}

/// What is left of an undo that was taken back.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TakenBack {
    /// Paths somebody else changed since. They keep that content.
    pub kept: Vec<RepoPath>,
    /// What could not be done, and why.
    pub stuck: Vec<String>,
}

impl<'a> Undo<'a> {
    /// Makes room for an undo. Nothing in the work tree changes before [`Self::start`].
    pub(super) fn prepare(root: &'a Path, git_dir: &Path) -> io::Result<Self> {
        let name = format!("{PREFIX}{}", Uuid::new_v4());
        let undo = Self::at(root, git_dir, &name);
        fs::create_dir(&undo.dir)?;
        fs::create_dir(&undo.files)?;
        if !undo.files.starts_with(&undo.dir) {
            fs::write(undo.files.join(".gitignore"), "*\n")?;
        }
        Ok(undo)
    }

    fn at(root: &'a Path, git_dir: &Path, name: &str) -> Self {
        let dir = git_dir.join(name);
        let files = match on_one_file_system(root, git_dir) {
            true => dir.join("files"),
            false => root.join(format!(".{name}")),
        };
        let journal = Journal {
            version: JOURNAL_VERSION,
            swaps: Vec::new(),
            new_dirs: Vec::new(),
            branch: None,
            trash: None,
        };
        Self {
            root,
            dir,
            files,
            journal,
        }
    }

    /// A place for other files of the undo.
    pub(super) fn scratch(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Where to write the index that takes over when the undo is committed, if it changes.
    pub(super) fn new_index(&self) -> PathBuf {
        self.dir.join(NEW_INDEX)
    }

    /// Where the user finds the replaced files while they cannot go back.
    pub(super) fn whereabouts(&self) -> String {
        let trash = self.journal.trash.as_ref();
        match trash {
            Some(trash) => format!("`git show {trash}:<file>` prints each replaced file"),
            None => "no file was replaced".to_owned(),
        }
    }

    /// Where the new file of swap `n` waits. An exchange leaves the old one there.
    pub(super) fn incoming(&self, n: usize) -> PathBuf {
        self.files.join(n.to_string())
    }

    /// Where the old file of swap `n` goes otherwise.
    fn outgoing(&self, n: usize) -> PathBuf {
        self.files.join(format!("{n}.old"))
    }

    fn place(&self, swap: &Swap) -> PathBuf {
        self.root.join(to_path(&swap.path))
    }

    /// Writes down what is about to happen, then locks the index of the user.
    pub(super) fn start(
        &mut self,
        swaps: Vec<Swap>,
        branch: Option<BranchMove>,
        trash: Option<String>,
    ) -> Result<(), WorkspaceError> {
        let mut new_dirs: Vec<RepoPath> = swaps
            .iter()
            .filter(|swap| swap.new.is_some())
            .flat_map(|swap| ancestors(&swap.path))
            .filter(|dir| !self.root.join(to_path(dir)).is_dir())
            .map(<[u8]>::to_vec)
            .collect();
        new_dirs.sort();
        new_dirs.dedup();
        self.journal = Journal {
            version: JOURNAL_VERSION,
            swaps,
            new_dirs,
            branch,
            trash,
        };
        let text = serde_json::to_vec(&self.journal).map_err(io::Error::other)?;
        let draft = self.dir.join("journal.draft");
        let mut file = fs::File::create(&draft)?;
        file.write_all(&text)?;
        // An empty journal after a power cut could not take anything back.
        file.sync_all()?;
        drop(file);
        fs::rename(&draft, self.dir.join(JOURNAL))?;
        step();

        let lock = self.index_lock()?;
        let prepared = self.dir.join("lock");
        fs::write(&prepared, self.lock_text())?;
        match rename_new(&prepared, &lock) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                Err(WorkspaceError::RewindRefused(format!(
                    "git is busy in this work tree. If no git command is running, delete {} and undo again",
                    lock.display()
                )))
            }
            locked => {
                step();
                Ok(locked?)
            }
        }
    }

    fn index_lock(&self) -> Result<PathBuf, WorkspaceError> {
        let mut lock = git_path(self.root, "index")?.into_os_string();
        lock.push(".lock");
        Ok(PathBuf::from(lock))
    }

    /// Tells the lock of this undo from every other. Only the name of the directory, because
    /// its path has several spellings.
    fn lock_text(&self) -> String {
        format!("held by {}\n", self.dir_name())
    }

    fn holds_index_lock(&self) -> Result<bool, WorkspaceError> {
        let text = fs::read(self.index_lock()?);
        Ok(text.is_ok_and(|text| text == self.lock_text().as_bytes()))
    }

    fn unlock_index(&self) -> Result<(), WorkspaceError> {
        if self.holds_index_lock()? {
            fs::remove_file(self.index_lock()?)?;
        }
        Ok(())
    }

    /// Swaps every file and moves the branch. After an error, [`Self::take_back`] is due.
    pub(super) fn apply(&self) -> Result<(), WorkspaceError> {
        for (n, swap) in self.journal.swaps.iter().enumerate() {
            self.swap(n, swap).map_err(|err| {
                let name = printable(&String::from_utf8_lossy(&swap.path));
                WorkspaceError::RewindRefused(format!("{name} could not be replaced ({err})"))
            })?;
        }
        if let Some(branch) = &self.journal.branch {
            branch.go(Git::at(self.root), &branch.from, &branch.to)?;
            step();
        }
        Ok(())
    }

    fn swap(&self, n: usize, swap: &Swap) -> io::Result<()> {
        let (place, incoming, outgoing) = (self.place(swap), self.incoming(n), self.outgoing(n));
        let meta = fs::symlink_metadata(&place).ok();
        let is_dir = meta.as_ref().is_some_and(fs::Metadata::is_dir);
        let now = meta.filter(|_| !is_dir).as_ref().map(Stamp::of);
        if now != swap.old {
            return Err(being_changed());
        }
        let is_old = |at: &Path| match (&swap.old, Stamp::at(at)) {
            (Some(old), Some(now)) => old.is_same_file(&now),
            _ => false,
        };
        if swap.old.is_none() {
            if is_dir {
                fs::rename(&place, &outgoing)?;
                step();
                if holds_a_file(&outgoing)? {
                    rename_new(&outgoing, &place)?;
                    return Err(being_changed());
                }
            }
            for dir in ancestors(&swap.path).collect::<Vec<_>>().into_iter().rev() {
                let dir = self.root.join(to_path(dir));
                if !dir.is_dir() {
                    fs::create_dir(&dir)?;
                    step();
                }
            }
            return rename_new(&incoming, &place)
                .inspect(|()| step())
                .map_err(|err| match err.kind() {
                    io::ErrorKind::AlreadyExists => being_changed(),
                    _ => err,
                });
        }
        if swap.new.is_none() {
            before_swap(&place);
            fs::rename(&place, &outgoing)?;
            step();
            if !is_old(&outgoing) {
                rename_new(&outgoing, &place)?;
                return Err(being_changed());
            }
            return Ok(());
        }
        before_swap(&place);
        if exchange(&incoming, &place)? {
            step();
            if !is_old(&incoming) {
                exchange(&incoming, &place)?;
                return Err(being_changed());
            }
            return Ok(());
        }
        // Without an exchange, a second name keeps the old file while the new one takes over.
        if fs::hard_link(&place, &outgoing).is_err() {
            copy_file(&place, &outgoing)?;
        }
        step();
        if !is_old(&place) {
            return Err(being_changed());
        }
        fs::rename(&incoming, &place)?;
        step();
        Ok(())
    }

    /// Puts everything back that is still as this undo left it, and unlocks the index.
    pub(super) fn take_back(&self) -> TakenBack {
        let mut left = TakenBack::default();
        let mut attempt = |what: &str, result: Result<(), WorkspaceError>| {
            if let Err(err) = result {
                left.stuck.push(format!("{what}: {err}"));
            }
        };
        if let Some(branch) = &self.journal.branch {
            let git = Git::at(self.root);
            let at = git.line(&["rev-parse", "--verify", &branch.reference]);
            if at.is_ok_and(|at| at == branch.to) {
                let moved = branch.go(git, &branch.to, &branch.from);
                attempt(&branch.reference, moved);
                step();
            }
        }
        let mut kept = Vec::new();
        for (n, swap) in self.journal.swaps.iter().enumerate().rev() {
            let back = self.swap_back(n, swap);
            let made = |dir: &&[u8]| self.journal.new_dirs.iter().any(|new| new == dir);
            for dir in ancestors(&swap.path).take_while(made) {
                // Stays when someone else uses it by now.
                let _ = fs::remove_dir(self.root.join(to_path(dir)));
            }
            match back {
                Ok(true) => {}
                Ok(false) => kept.push(swap.path.clone()),
                Err(err) => {
                    let name = printable(&String::from_utf8_lossy(&swap.path));
                    attempt(&name, Err(err.into()));
                }
            }
        }
        attempt("the index lock", self.unlock_index());
        left.kept = kept;
        left
    }

    /// `false` when somebody changed the path since, which then stays as it is.
    fn swap_back(&self, n: usize, swap: &Swap) -> io::Result<bool> {
        let (place, incoming, outgoing) = (self.place(swap), self.incoming(n), self.outgoing(n));
        let is = |at: Option<Stamp>, stamp: &Option<Stamp>| match (at, stamp) {
            (Some(at), Some(stamp)) => stamp.is_same_file(&at),
            _ => false,
        };
        if fs::symlink_metadata(&place).is_err() {
            // An old file that was only taken away, or a directory that made room.
            let taken_away = outgoing.symlink_metadata().is_ok();
            if taken_away && (swap.new.is_none() || swap.old.is_none()) {
                if let Some(parent) = place.parent() {
                    fs::create_dir_all(parent)?;
                }
                rename_new(&outgoing, &place)?;
                step();
            }
            return Ok(swap.old.is_none() || taken_away && swap.new.is_none());
        }
        let now = Stamp::at(&place);
        if is(now.clone(), &swap.new) {
            if swap.old.is_some() && outgoing.symlink_metadata().is_ok() {
                fs::rename(&outgoing, &place)?;
            } else if swap.old.is_some() {
                exchange(&incoming, &place)?;
            } else {
                fs::rename(&place, &incoming)?;
                step();
                if outgoing.symlink_metadata().is_ok() {
                    rename_new(&outgoing, &place)?;
                }
            }
            step();
            return Ok(true);
        }
        // Not swapped yet, or not Dingo's any more.
        Ok(match &swap.old {
            Some(_) => is(now, &swap.old),
            None => place.is_dir() || incoming.symlink_metadata().is_ok(),
        })
    }

    /// Makes the undo final. From here on only [`Self::clean_up`] is left.
    pub(super) fn commit(&self) -> io::Result<()> {
        fs::write(self.dir.join(COMMITTED), "")?;
        step();
        Ok(())
    }

    /// Puts the new index in place and deletes what the undo leaves behind. Returns where the
    /// old files are if a program wrote to one of them after it was replaced.
    pub(super) fn clean_up(self) -> Result<Option<PathBuf>, WorkspaceError> {
        let index = self.dir.join(NEW_INDEX);
        // Once somebody removed the lock, the index may be newer than this one.
        if index.exists() && self.holds_index_lock()? {
            fs::rename(&index, git_path(self.root, "index")?)?;
            step();
        }
        self.unlock_index()?;
        step();
        for swap in &self.journal.swaps {
            let mut dirs = ancestors(&swap.path);
            // Stops at the first one that is not empty.
            while dirs.next().is_some_and(|dir| {
                let dir = self.root.join(to_path(dir));
                !dir.exists() || fs::remove_dir(dir).is_ok()
            }) {}
        }
        step();
        Ok(self.delete_or_keep()?)
    }

    /// Deletes the undo. Files that are neither the old nor the new ones are somebody's work,
    /// written while they changed places, and move to the directory this returns.
    fn delete_or_keep(&self) -> io::Result<Option<PathBuf>> {
        let keep = self
            .dir
            .with_file_name(self.dir_name().replace(PREFIX, "dingo-kept-"));
        for (n, swap) in self.journal.swaps.iter().enumerate() {
            for path in [self.incoming(n), self.outgoing(n)] {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let now = Stamp::of(&meta);
                if Stamp::at(&self.place(swap)).is_some_and(|at| at.is_same_file(&now)) {
                    // A second name of the file that is in place.
                    continue;
                }
                // A copy has another inode, so that says nothing here.
                let mut known = [&swap.old, &swap.new].into_iter().flatten();
                let is_foreign = match meta.is_dir() {
                    true => holds_a_file(&path)?,
                    false => !known.any(|s| (s.modified, s.len) == (now.modified, now.len)),
                };
                if is_foreign {
                    let to = keep.join(to_path(&swap.path));
                    fs::create_dir_all(to.parent().unwrap_or(&keep))?;
                    if fs::rename(&path, &to).is_err() {
                        copy_file(&path, &to)?;
                    }
                }
            }
        }
        self.delete()?;
        Ok(keep.exists().then_some(keep))
    }

    fn dir_name(&self) -> String {
        let name = self.dir.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    /// Deletes the files of the undo, the journal last.
    fn delete(&self) -> io::Result<()> {
        if self.files.exists() {
            fs::remove_dir_all(&self.files)?;
        }
        step();
        // Without a journal nothing is left to do but to delete the rest.
        let _ = fs::remove_file(self.dir.join(JOURNAL));
        step();
        fs::remove_dir_all(&self.dir)
    }

    /// Deletes an undo that changed nothing or was taken back. The replaced files stay in git
    /// if any of them could not come back.
    pub(super) fn discard(self, left: &TakenBack) -> Option<PathBuf> {
        if let Some(trash) = self.journal.trash.as_ref().filter(|_| left.kept.is_empty()) {
            let _ = Git::at(self.root).line(&["update-ref", "-d", trash]);
        }
        self.delete_or_keep().ok().flatten()
    }

    /// Finishes or takes back what a dead process left.
    fn settle(self) -> Result<(), WorkspaceError> {
        if !self.dir.join(JOURNAL).exists() {
            return Ok(self.delete()?);
        }
        if self.dir.join(COMMITTED).exists() {
            return self.clean_up().map(drop);
        }
        let left = self.take_back();
        if !left.stuck.is_empty() {
            return Err(WorkspaceError::Io(io::Error::other(format!(
                "an earlier undo was interrupted and could not be taken back yet ({}). Dingo tries again on the next undo or turn; {}",
                left.stuck.join("; "),
                self.whereabouts()
            ))));
        }
        let mut notice = format!(
            "took back an undo that was interrupted in {}",
            self.root.display()
        );
        if !left.kept.is_empty() {
            let kept = listed(&left.kept);
            let whereabouts = self.whereabouts();
            notice.push_str(&format!("; {kept} changed since and stayed; {whereabouts}"));
        }
        if let Some(kept) = self.discard(&left) {
            notice.push_str(&format!(
                "; a version saved meanwhile is in {}",
                kept.display()
            ));
        }
        eprintln!("dingo: {notice}");
        Ok(())
    }
}

impl Journal {
    /// Reads the journal of a dead process. Anyone who can write to the git directory can
    /// leave one, so it only gets to name what an undo itself would touch.
    fn read(undo: &Undo) -> Result<Option<Self>, String> {
        let is_dir = |dir: &Path| fs::symlink_metadata(dir).map(|meta| meta.is_dir());
        if !is_dir(&undo.dir).unwrap_or(false) || is_dir(&undo.files).is_ok_and(|yes| !yes) {
            return Err("it is not a directory of its own".to_owned());
        }
        let text = match fs::read(undo.dir.join(JOURNAL)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            text => text.map_err(|err| err.to_string())?,
        };
        let journal: Self = serde_json::from_slice(&text)
            .map_err(|_| "this version of Dingo cannot read its journal".to_owned())?;
        if journal.version != JOURNAL_VERSION {
            return Err("another version of Dingo wrote its journal".to_owned());
        }
        let paths = journal.swaps.iter().map(|swap| &swap.path);
        if let Some(path) = paths
            .chain(&journal.new_dirs)
            .find(|path| !stays_inside(undo.root, path))
        {
            let path = printable(&String::from_utf8_lossy(path));
            return Err(format!("its journal names {path}, which no undo touches"));
        }
        let is_commit = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
        let branch_is_ours = journal.branch.as_ref().map_or(true, |branch| {
            (branch.reference == "HEAD" || branch.reference.starts_with("refs/heads/"))
                && is_commit(&branch.from)
                && is_commit(&branch.to)
        });
        let trash = journal.trash.as_ref();
        if !branch_is_ours || trash.is_some_and(|trash| !trash.starts_with(TRASH_PREFIX)) {
            return Err("its journal names a ref that no undo touches".to_owned());
        }
        Ok(Some(journal))
    }
}

/// Whether `path` is a file of the work tree `root`, neither in a git directory nor behind a
/// link that leads elsewhere.
fn stays_inside(root: &Path, path: &[u8]) -> bool {
    let path_in_tree = to_path(path);
    let mut parts = path_in_tree.components().peekable();
    parts.peek().is_some()
        && parts.all(|part| match part {
            Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
            _ => false,
        })
        && ancestors(path).all(|dir| {
            fs::symlink_metadata(root.join(to_path(dir))).map_or(true, |meta| !meta.is_symlink())
        })
}

impl BranchMove {
    /// Git refuses the move when the branch is no longer at `from`.
    fn go(&self, git: Git, from: &str, to: &str) -> Result<(), WorkspaceError> {
        let mut args = vec!["update-ref", "-m", "dingo: undo"];
        if self.reference == "HEAD" {
            args.push("--no-deref");
        }
        args.extend([self.reference.as_str(), to, from]);
        git.line(&args).map(drop)
    }
}

/// The undos that processes left in `git_dir`.
fn left_behind(git_dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(git_dir).into_iter().flatten().flatten();
    let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
    names.filter(|name| name.starts_with(PREFIX)).collect()
}

/// Finishes or takes back every undo that a process left halfway in the work tree `root`.
/// Waits for one that is under way.
pub(super) fn settle(root: &Path, git_dir: &Path) -> Result<(), WorkspaceError> {
    if left_behind(git_dir).is_empty() {
        return Ok(());
    }
    let merge = open_git_lock(root, MERGE_LOCK)?;
    lock_file_exclusive(&merge)?;
    let _live = LiveTurns::lock(git_dir)?;
    settle_locked(root, git_dir)
}

/// [`settle`] for a caller that holds the locks.
pub(super) fn settle_locked(root: &Path, git_dir: &Path) -> Result<(), WorkspaceError> {
    for name in left_behind(git_dir) {
        let mut undo = Undo::at(root, git_dir, &name);
        match Journal::read(&undo) {
            Ok(Some(journal)) => undo.journal = journal,
            Ok(None) => {}
            Err(why) => {
                return Err(WorkspaceError::RewindRefused(format!(
                    "an earlier undo was interrupted and cannot be taken back: {why}. Check your files, then delete {}",
                    undo.dir.display()
                )))
            }
        }
        undo.settle()?;
    }
    Ok(())
}

/// [`settle`] for the daemon: never waits, and leaves a busy work tree to its next turn.
pub(super) fn settle_if_idle(root: &Path) -> Result<(), WorkspaceError> {
    let Some(git_dir) = git_dir_of(root).filter(|git_dir| !left_behind(git_dir).is_empty()) else {
        return Ok(());
    };
    let merge = open_git_lock(root, MERGE_LOCK)?;
    let live = LiveTurns::open(&git_dir)?;
    if !try_lock_file_exclusive(&merge)? || !try_lock_file_exclusive(&live)? {
        return Ok(());
    }
    settle_locked(root, &git_dir)
}

/// The git directory of the work tree `root`, without starting git.
fn git_dir_of(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = fs::read_to_string(git).ok()?;
    Some(root.join(text.strip_prefix("gitdir: ")?.trim_end()))
}

fn being_changed() -> io::Error {
    io::Error::other("it is being changed right now")
}

fn holds_a_file(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || holds_a_file(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn on_one_file_system(a: &Path, b: &Path) -> bool {
    !test_lacks("shared-volume") && volume(a) == volume(b)
}

#[cfg(unix)]
fn volume(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(fs::metadata(path).ok()?.dev())
}

#[cfg(not(unix))]
fn volume(path: &Path) -> Option<std::ffi::OsString> {
    let path = fs::canonicalize(path).ok()?;
    Some(path.components().next()?.as_os_str().to_owned())
}

/// Renames `from` to `to` in one step, or fails with `AlreadyExists` when something is there.
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if !test_lacks("exchange") {
        match rename_with(from, to, RENAME_NEW) {
            Err(err) if is_unsupported(&err) => {}
            renamed => return renamed,
        }
    }
    // A link never replaces anything either.
    match fs::hard_link(from, to) {
        Ok(()) => return fs::remove_file(from),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(err),
        Err(_) => {}
    }
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}

/// Lets two files change places in one step. `false` where the system cannot do that.
fn exchange(a: &Path, b: &Path) -> io::Result<bool> {
    if test_lacks("exchange") {
        return Ok(false);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return match rename_with(a, b, RENAME_BOTH) {
        Err(err) if is_unsupported(&err) => Ok(false),
        renamed => renamed.map(|()| true),
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (a, b);
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
const RENAME_NEW: libc::c_uint = libc::RENAME_EXCL;
#[cfg(target_os = "macos")]
const RENAME_BOTH: libc::c_uint = libc::RENAME_SWAP;
#[cfg(target_os = "linux")]
const RENAME_NEW: libc::c_uint = 1;
#[cfg(target_os = "linux")]
const RENAME_BOTH: libc::c_uint = 2;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn rename_with(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (name(from)?, name(to)?);
    // SAFETY: both names are valid C strings for the duration of the call.
    #[cfg(target_os = "macos")]
    let result = i64::from(unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) });
    // SAFETY: as above. The C library may be older than its wrapper for this call.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    } as i64;
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn is_unsupported(err: &io::Error) -> bool {
    let code = err.raw_os_error();
    [libc::ENOTSUP, libc::EINVAL, libc::ENOSYS]
        .map(Some)
        .contains(&code)
}

pub(super) fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(from)?.is_symlink() {
        return make_symlink(&fs::read_link(from)?, to);
    }
    fs::copy(from, to)?;
    let modified = fs::metadata(from)?.modified()?;
    let mut open = fs::File::options();
    // The copy may be read-only, which only Windows minds here.
    open.read(true).write(cfg!(windows));
    open.open(to)?.set_modified(modified)
}

pub(super) fn make_symlink(target: &Path, at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, at);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, at);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, at);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Whether the tests ask for a file system that lacks something. Only debug builds listen.
fn test_lacks(what: &str) -> bool {
    cfg!(debug_assertions)
        && std::env::var("DINGO_TEST_UNDO_LACKS").is_ok_and(|lacks| lacks.contains(what))
}

/// A moment at which the process may die. Debug builds do so at the step that
/// `DINGO_TEST_UNDO_DIES_AT` names, for the tests of this file's promise.
fn step() {
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static STEPS: AtomicU64 = AtomicU64::new(1);
        let step = STEPS.fetch_add(1, Ordering::Relaxed);
        let dies_at = std::env::var("DINGO_TEST_UNDO_DIES_AT");
        if dies_at.is_ok_and(|at| at.parse() == Ok(step)) {
            std::process::exit(9);
        }
    }
}

/// The last moment for someone else to change `place`.
fn before_swap(place: &Path) {
    #[cfg(test)]
    tests::BEFORE_SWAP.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(place);
        }
    });
    #[cfg(not(test))]
    let _ = place;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::command_output;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        pub(super) static BEFORE_SWAP: std::cell::RefCell<Option<Hook>> =
            const { std::cell::RefCell::new(None) };
    }

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            BEFORE_SWAP.set(None);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A repository with the files `a` and `b`.
    fn repo() -> Dir {
        let dir = std::env::temp_dir().join(format!("dingo-swap-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let mut init = std::process::Command::new("git");
        init.args(["init", "-q"]).current_dir(&dir);
        assert!(command_output(init).unwrap().status.success());
        fs::write(dir.join("a"), "old a").unwrap();
        fs::write(dir.join("b"), "old b").unwrap();
        Dir(dir)
    }

    /// Prepares an undo that writes `new x` to every `(x, true)` and deletes every `(x, false)`.
    fn undo<'a>(root: &'a Path, files: &[(&str, bool)]) -> Undo<'a> {
        let mut undo = Undo::prepare(root, &root.join(".git")).unwrap();
        let mut swaps = Vec::new();
        for (n, (name, replaced)) in files.iter().enumerate() {
            if *replaced {
                fs::write(undo.incoming(n), format!("new {name}")).unwrap();
            }
            swaps.push(Swap {
                path: name.as_bytes().to_vec(),
                old: Stamp::at(&root.join(name)),
                new: Stamp::at(&undo.incoming(n)),
            });
        }
        undo.start(swaps, None, None).unwrap();
        undo
    }

    fn read(root: &Path, name: &str) -> String {
        fs::read_to_string(root.join(name)).unwrap_or_default()
    }

    /// Saves `text` as an editor does, which writes a new file and renames it.
    fn save(place: &Path, text: &str) {
        let draft = place.with_extension("draft");
        fs::write(&draft, text).unwrap();
        fs::rename(&draft, place).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap().flatten();
        let names = entries.map(|entry| entry.file_name().to_string_lossy().into_owned());
        let mut names: Vec<String> = names.filter(|name| name.contains("dingo")).collect();
        names.sort();
        names
    }

    #[test]
    fn a_save_at_the_last_moment_is_put_back() {
        for replaced in [true, false] {
            let dir = repo();
            let undo = undo(&dir.0, &[("a", true), ("b", replaced)]);
            BEFORE_SWAP.set(Some(Box::new(|place| {
                if place.ends_with("b") {
                    save(place, "user b");
                }
            })));
            assert!(undo.apply().is_err());
            let left = undo.take_back();
            assert_eq!(left.stuck, [""; 0]);
            assert_eq!(undo.discard(&left), None);
            assert_eq!(read(&dir.0, "a"), "old a");
            assert_eq!(read(&dir.0, "b"), "user b");
            assert_eq!(names(&dir.0.join(".git")), [""; 0]);
        }
    }

    #[test]
    fn a_file_that_appears_where_a_new_one_goes_stays() {
        let dir = repo();
        let undo = undo(&dir.0, &[("a", true), ("c", true)]);
        fs::write(dir.0.join("c"), "user c").unwrap();
        assert!(undo.apply().is_err());
        let left = undo.take_back();
        undo.discard(&left);
        assert_eq!(read(&dir.0, "a"), "old a");
        assert_eq!(read(&dir.0, "c"), "user c");
    }

    /// The first file was swapped and saved again before the undo failed at the second.
    #[test]
    fn taking_an_undo_back_keeps_a_save_and_goes_on() {
        let dir = repo();
        fs::write(dir.0.join("c"), "old c").unwrap();
        let undo = undo(&dir.0, &[("a", true), ("b", true), ("c", true)]);
        undo.apply().unwrap();
        save(&dir.0.join("b"), "user b");
        let left = undo.take_back();
        assert_eq!(left.kept, [b"b".to_vec()]);
        assert_eq!(read(&dir.0, "a"), "old a");
        assert_eq!(read(&dir.0, "b"), "user b");
        assert_eq!(read(&dir.0, "c"), "old c");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_go_back_is_named_and_the_others_do() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo();
        let locked = dir.0.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("c"), "old c").unwrap();
        let set_mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode));
        let undo = undo(&dir.0, &[("a", true), ("locked/c", true), ("b", true)]);
        undo.apply().unwrap();
        set_mode(0o555).unwrap();
        let left = undo.take_back();
        set_mode(0o755).unwrap();
        assert_eq!(left.stuck.len(), 1);
        assert!(left.stuck[0].starts_with("locked/c"), "{left:?}");
        assert_eq!(read(&dir.0, "a"), "old a");
        assert_eq!(read(&dir.0, "b"), "old b");

        // The next undo or turn tries again.
        drop(undo);
        settle(&dir.0, &dir.0.join(".git")).unwrap();
        assert_eq!(read(&dir.0, "locked/c"), "old c");
        assert!(!dir.0.join(".git/index.lock").exists());
    }

    /// A program that had the old file open writes to it after the swap.
    #[test]
    fn what_is_written_to_a_replaced_file_is_kept() {
        use std::io::Write as _;
        let dir = repo();
        let mut open = fs::File::options()
            .append(true)
            .open(dir.0.join("a"))
            .unwrap();
        let undo = undo(&dir.0, &[("a", true)]);
        undo.apply().unwrap();
        open.write_all(b" and more").unwrap();
        drop(open);
        undo.commit().unwrap();
        let kept = undo.clean_up().unwrap().expect("kept");
        assert_eq!(read(&kept, "a"), "old a and more");
        assert_eq!(read(&dir.0, "a"), "new a");
    }

    /// Leaves the undo as a dead process would, with its journal changed by `edit`.
    fn plant(undo: Undo, edit: impl FnOnce(&mut Journal)) -> PathBuf {
        let mut journal = undo.journal;
        edit(&mut journal);
        let text = serde_json::to_vec(&journal).unwrap();
        fs::write(undo.dir.join(JOURNAL), text).unwrap();
        undo.dir
    }

    #[test]
    fn a_planted_journal_reaches_nothing_outside_the_work_tree() {
        let outside = repo();
        let victim = outside.0.join("a");
        let up = format!("../{}/a", outside.0.file_name().unwrap().to_string_lossy());
        let absolute = victim.to_string_lossy().into_owned();
        let mut paths = vec![
            up.as_str(),
            &absolute,
            "b/../../x",
            ".git/config",
            ".GIT/x",
            "",
        ];
        if cfg!(unix) {
            paths.push("link/a");
        }
        for path in paths {
            let dir = repo();
            #[cfg(unix)]
            make_symlink(&outside.0, &dir.0.join("link")).unwrap();
            let config = read(&dir.0, ".git/config");
            let planted = plant(undo(&dir.0, &[("a", true)]), |journal| {
                // Taking this back would remove the file at `path` as one Dingo had placed.
                journal.swaps[0].path = path.as_bytes().to_vec();
                journal.swaps[0].old = None;
                journal.swaps[0].new = Stamp::at(&dir.0.join(path));
            });
            let refused = settle(&dir.0, &dir.0.join(".git")).unwrap_err().to_string();
            assert!(
                refused.contains(&planted.display().to_string()),
                "{refused}"
            );
            assert_eq!(read(&outside.0, "a"), "old a", "{path}");
            assert_eq!(read(&dir.0, ".git/config"), config, "{path}");
        }
    }

    #[test]
    fn a_planted_journal_moves_no_ref_of_its_choice() {
        let edits: [fn(&mut Journal); 4] = [
            |journal| journal.trash = Some("refs/heads/main".to_owned()),
            |journal| {
                journal.branch = Some(BranchMove {
                    reference: "refs/tags/v1".to_owned(),
                    from: "a1".to_owned(),
                    to: "b2".to_owned(),
                });
            },
            |journal| {
                journal.branch = Some(BranchMove {
                    reference: "HEAD".to_owned(),
                    from: "a1".to_owned(),
                    to: "--stdin".to_owned(),
                });
            },
            |journal| journal.version += 1,
        ];
        for edit in edits {
            let dir = repo();
            plant(undo(&dir.0, &[("a", true)]), edit);
            assert!(settle(&dir.0, &dir.0.join(".git")).is_err());
        }
    }

    /// The daemon and git spell the git directory differently on Windows and in submodules.
    #[test]
    fn the_index_lock_is_recognised_under_another_spelling_of_the_path() {
        let dir = repo();
        let undo = undo(&dir.0, &[("a", true)]);
        undo.apply().unwrap();
        drop(undo);
        assert!(dir.0.join(".git/index.lock").exists());
        let other = dir.0.join("..").join(dir.0.file_name().unwrap());
        settle(&dir.0, &other.join(".git")).unwrap();
        assert!(!dir.0.join(".git/index.lock").exists());
        assert_eq!(read(&dir.0, "a"), "old a");
    }
}
