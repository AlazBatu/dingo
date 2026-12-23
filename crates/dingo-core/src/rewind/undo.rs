//! Takes the changes of recorded turns back, file by file.
//!
//! Everything is decided before the first file is touched. A file is put back only while it
//! still holds the exact bytes the last undone turn left; otherwise the whole undo is refused.
//! No other path is read, written, or removed. A failure halfway puts every file back.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::changes::{git_path, recorded_turns, RecordedTurn};
use super::git::{
    ancestors, path_bytes, records, split_once, to_path, Entries, Entry, Git, OnDisk, RepoPath,
    Scratch, Stamp,
};
use super::live_turns::LiveTurns;
use crate::process::try_lock_file_exclusive;
use crate::store::now_ms;
use crate::trust::printable;
use crate::workspace::{open_git_lock, WorkspaceError, MERGE_LOCK, WRITER_LOCK};

/// How long an undo waits for a turn or merge under way before it is refused.
const LOCK_WAIT: Duration = Duration::from_secs(3);

/// Where the content an undo replaces is kept, newest name last.
const TRASH_PREFIX: &str = "refs/dingo/trash/undo-";
const TRASH_KEPT: usize = 50;

fn refused<T>(why: impl Into<String>) -> Result<T, WorkspaceError> {
    Err(WorkspaceError::RewindRefused(why.into()))
}

/// Up to five paths, safe to print.
fn listed<'p>(paths: impl IntoIterator<Item = &'p RepoPath>) -> String {
    let names: Vec<String> = paths
        .into_iter()
        .map(|path| printable(&String::from_utf8_lossy(path)))
        .collect();
    let extra = names.len().saturating_sub(5);
    let mut out = names[..names.len() - extra].join(", ");
    if extra > 0 {
        out.push_str(&format!(" and {extra} more"));
    }
    out
}

/// A work tree no turn or merge of Dingo works in while this is held.
pub(crate) struct LockedWorkTree {
    dir: PathBuf,
    git_dir: PathBuf,
    live: LiveTurns,
    _writer: fs::File,
    _merge: fs::File,
}

/// What an undo does to one path: from the oldest state to restore to the newest it expects.
#[derive(Debug)]
struct Planned {
    target: Option<Entry>,
    after: Option<Entry>,
    disk: Option<Entry>,
    /// Nobody changed the file between two of the turns.
    unbroken: bool,
}

type Plan = BTreeMap<RepoPath, Planned>;

/// One file to move away, replace, or create.
#[derive(Debug)]
struct Swap {
    path: RepoPath,
    old: Option<(Entry, Option<Stamp>)>,
    new: bool,
    /// The turns did not change whether the file is executable.
    same_mode: bool,
}

struct BranchMove {
    reference: String,
    from: String,
    to: String,
}

impl LockedWorkTree {
    /// Locks `dir`, which must be the top level of a work tree: a stale directory must never
    /// resolve to an enclosing repository.
    pub(crate) fn lock(dir: &Path) -> Result<Self, WorkspaceError> {
        let git = Git::at(dir);
        let is_top = git
            .line(&["rev-parse", "--show-toplevel"])
            .ok()
            .and_then(|top| fs::canonicalize(top).ok())
            .is_some_and(|top| fs::canonicalize(dir).is_ok_and(|dir| dir == top));
        if !is_top {
            return refused(format!(
                "{} is no longer a git work tree (merged or removed)",
                dir.display()
            ));
        }
        let git_dir = PathBuf::from(git.line(&["rev-parse", "--absolute-git-dir"])?);
        let deadline = Instant::now() + LOCK_WAIT;
        let wait = |file: fs::File, who: &str| {
            while !try_lock_file_exclusive(&file)? {
                if Instant::now() >= deadline {
                    let dir = dir.display();
                    return refused(format!("{who} in {dir}; try again when it is done"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(file)
        };
        // The order in which a merge takes them.
        let writer = wait(open_git_lock(dir, WRITER_LOCK)?, "a session is working")?;
        let merge = wait(open_git_lock(dir, MERGE_LOCK)?, "a merge is running")?;
        let live = wait(LiveTurns::open(&git_dir)?, "a turn is starting")?;
        Ok(Self {
            dir: dir.to_path_buf(),
            git_dir,
            live: LiveTurns::locked(live),
            _writer: writer,
            _merge: merge,
        })
    }

    /// Undoes the turns that `ends` record, given newest first.
    pub(crate) fn undo(mut self, ends: &[String]) -> Result<(), WorkspaceError> {
        let git = Git::at(&self.dir);
        let mut turns = Vec::new();
        for end in ends {
            turns.extend(recorded_turns(git, end)?);
        }
        let Some(oldest) = turns.last() else {
            return Ok(());
        };
        refuse_unclear_turns(git, &turns)?;
        let plan = plan(&turns);

        // Inside the git directory, so that moving files is a rename and stays invisible.
        let scratch = Scratch::new_in(&self.git_dir)?;
        let restored = scratch.join("restored");
        fs::create_dir(&restored)?;
        let written = self.write_targets(&plan, &oldest.start, &scratch, &restored);
        let swaps = self.swaps(&plan, &restored, written)?;
        let branch = plan_branch(git, &turns, &plan, &scratch.join("tree-index"))?;
        let trash = save_replaced(git, &swaps, &branch, &scratch.join("trash-index"))?;

        self.live.mark_shared()?;
        let mut files = MovedFiles::new(&self.dir);
        let mut apply = || -> Result<(), WorkspaceError> {
            let index = lock_index(git, &branch, &plan, &scratch)?;
            files.swap(&swaps, &restored, &scratch.join("replaced"))?;
            let Some(branch) = &branch else {
                return index.commit();
            };
            git.line(&branch.command(&branch.from, &branch.to))?;
            index.commit().inspect_err(|_| {
                let _ = git.line(&branch.command(&branch.to, &branch.from));
            })
        };
        let applied = apply();
        if let Err(err) = applied {
            if let Err(stuck) = files.put_back() {
                let originals = scratch.keep();
                return Err(WorkspaceError::Io(io::Error::other(format!(
                    "the undo failed ({err}) and could not put every file back ({stuck}); the originals are in {}",
                    originals.display()
                ))));
            }
            if let Some(trash) = trash {
                let _ = git.line(&["update-ref", "-d", &trash]);
            }
            return Err(err);
        }
        prune_trash(git);
        Ok(())
    }

    /// Writes the files to restore under `restored`, the way a checkout of `start` would.
    fn write_targets(
        &self,
        plan: &Plan,
        start: &str,
        scratch: &Scratch,
        restored: &Path,
    ) -> Result<(), WorkspaceError> {
        let targets = || plan.iter().filter(|(_, planned)| planned.target.is_some());
        if targets().next().is_none() {
            return Ok(());
        }
        let mut names = Vec::new();
        for (path, _) in targets() {
            names.extend_from_slice(path);
            names.push(0);
        }
        // The attributes of `start` choose the filters, so its whole tree is in the index.
        let index = scratch.join("start-index");
        let git = Git::detached(restored, &self.git_dir).with_index(&index);
        git.line(&["read-tree", start])
            .and_then(|_| {
                git.update_index(targets().map(|(path, planned)| (path, planned.target.as_ref())))
            })
            .and_then(|()| git.bytes(&["checkout-index", "-f", "-z", "--stdin"], &names))
            .and_then(|_| {
                let missing = |(path, _): &(&RepoPath, &Planned)| {
                    fs::symlink_metadata(restored.join(to_path(path))).is_err()
                };
                match targets().find(missing) {
                    Some((path, _)) => Err(WorkspaceError::GitFailed {
                        action: "checkout-index".to_owned(),
                        stderr: format!("{} is missing", listed([path])),
                    }),
                    None => Ok(()),
                }
            })
            .or_else(|err| refused(format!("git cannot write the old files ({err})")))
    }

    /// Compares the plan with the disk. Any file that is not as the turns left it refuses the
    /// undo, except one that is already back to its old state.
    ///
    /// `written` says whether the old files are all in `restored`. They cannot be when an edit
    /// between two turns put a directory in the place of a file.
    fn swaps(
        &self,
        plan: &Plan,
        restored: &Path,
        written: Result<(), WorkspaceError>,
    ) -> Result<Vec<Swap>, WorkspaceError> {
        let now = Git::at(&self.dir).look(plan.keys(), false)?;
        let old = Git::detached(restored, &self.git_dir).look(plan.keys(), false)?;
        let file = |on_disk: &OnDisk| match on_disk {
            OnDisk::File(entry) => Some(entry.clone()),
            _ => None,
        };
        let mode = |entry: &Option<Entry>| entry.as_ref().map(|entry| entry.mode.clone());
        let as_the_turns_left_it = |path: &RepoPath, planned: &Planned| {
            let now = &now[path].on_disk;
            planned.unbroken && *now != OnDisk::Other && file(now) == planned.disk
        };
        let changed_since = |paths: &BTreeSet<RepoPath>| {
            refused(format!("changed since the turn ended: {}", listed(paths)))
        };
        let mut conflicts = BTreeSet::new();
        if written.is_err() {
            let changed = plan
                .iter()
                .filter(|(p, planned)| !as_the_turns_left_it(p, planned));
            conflicts.extend(changed.map(|(path, _)| path.clone()));
            return match conflicts.is_empty() {
                true => written.map(|()| Vec::new()),
                false => changed_since(&conflicts),
            };
        }
        let mut swaps = Vec::new();
        for (path, planned) in plan {
            let (now, target) = (&now[path], file(&old[path].on_disk));
            let current = file(&now.on_disk);
            if now.on_disk != OnDisk::Other && current == target {
                continue;
            }
            if !as_the_turns_left_it(path, planned) {
                conflicts.insert(path.clone());
                continue;
            }
            swaps.push(Swap {
                path: path.clone(),
                old: current.map(|entry| (entry, now.stamp.clone())),
                new: target.is_some(),
                same_mode: mode(&planned.target) == mode(&planned.after),
            });
        }
        // Files go before others take their place.
        swaps.sort_by_key(|swap| swap.new);
        let leaving: HashSet<&[u8]> = swaps
            .iter()
            .filter(|swap| swap.old.is_some())
            .map(|swap| swap.path.as_slice())
            .collect();
        for swap in swaps.iter().filter(|swap| swap.new) {
            self.find_obstacles(&swap.path, &leaving, &mut conflicts)?;
        }
        if !conflicts.is_empty() {
            return changed_since(&conflicts);
        }
        Ok(swaps)
    }

    /// Adds whatever stands where the file `path` has to go and is not `leaving` itself.
    fn find_obstacles(
        &self,
        path: &RepoPath,
        leaving: &HashSet<&[u8]>,
        conflicts: &mut BTreeSet<RepoPath>,
    ) -> io::Result<()> {
        let is_dir = |path: &Path| fs::symlink_metadata(path).map(|meta| meta.is_dir());
        for dir in ancestors(path) {
            if is_dir(&self.dir.join(to_path(dir))).is_ok_and(|is_dir| !is_dir)
                && !leaving.contains(dir)
            {
                conflicts.insert(dir.to_vec());
            }
        }
        let mut open = vec![self.dir.join(to_path(path))];
        while let Some(at) = open.pop() {
            if !is_dir(&at).unwrap_or(false) {
                continue;
            }
            for child in fs::read_dir(&at)? {
                let child = child?.path();
                let name = path_bytes(child.strip_prefix(&self.dir).unwrap_or(&child));
                if is_dir(&child)? {
                    open.push(child);
                } else if !leaving.contains(name.as_slice()) {
                    conflicts.insert(name);
                }
            }
        }
        Ok(())
    }
}

/// Some turns hold changes that cannot be told from other people's.
fn refuse_unclear_turns(git: Git, turns: &[RecordedTurn]) -> Result<(), WorkspaceError> {
    for turn in turns {
        if turn.shared && !turn.changes.is_empty() {
            return refused(format!(
                "another session worked in {} during the turn, so its changes cannot be told apart",
                git.dir().display()
            ));
        }
        if !turn.in_dingo_worktree && turn.head_before != turn.head_after {
            let newest = ["show", "-s", "--format=%h %s", &turn.head_after];
            let newest = git
                .line(&newest)
                .unwrap_or_else(|_| turn.head_after.clone());
            return refused(format!(
                "your checkout moved to another commit during the turn (\"{}\"). Dingo never moves your branch, so take the turn back with git, for example `git revert`",
                printable(&newest)
            ));
        }
    }
    Ok(())
}

fn plan(turns: &[RecordedTurn]) -> Plan {
    let mut plan = Plan::new();
    for turn in turns {
        for (path, change) in &turn.changes {
            match plan.get_mut(path) {
                Some(planned) => {
                    planned.unbroken &= planned.target == change.after;
                    planned.target = change.before.clone();
                }
                None => {
                    let planned = Planned {
                        target: change.before.clone(),
                        after: change.after.clone(),
                        disk: change.disk.clone(),
                        unbroken: true,
                    };
                    plan.insert(path.clone(), planned);
                }
            }
        }
    }
    plan
}

/// How the branch of a Dingo worktree follows the undo. The user's own branch never moves.
///
/// The commits of the undone turns are dropped when nothing else sits on top of them.
/// Otherwise a new commit takes the changes back.
fn plan_branch(
    git: Git,
    turns: &[RecordedTurn],
    plan: &Plan,
    scratch_index: &Path,
) -> Result<Option<BranchMove>, WorkspaceError> {
    let reference = git.head_ref();
    let ours = |turn: &RecordedTurn| turn.in_dingo_worktree && turn.branch == reference;
    let (Some(oldest), true) = (turns.last(), turns.iter().all(ours)) else {
        return Ok(None);
    };
    let from = git.head()?;
    let base = &oldest.head_before;
    if from == *base {
        return Ok(None);
    }
    let since = |from: &str, to: &str| git.lines(&["rev-list", to, &format!("^{from}")]);
    let own: BTreeSet<String> = turns
        .iter()
        .filter_map(|turn| since(&turn.head_before, &turn.head_after).ok())
        .flatten()
        .collect();
    let on_base = git.line(&["merge-base", "--is-ancestor", base, &from]);
    let to = if on_base.is_ok() && since(base, &from)?.is_subset(&own) {
        base.clone()
    } else {
        let committed = git.tree(&from)?;
        let undone = plan
            .iter()
            .filter(|(path, planned)| committed.get(*path) == planned.after.as_ref())
            .map(|(path, planned)| (path, planned.target.as_ref()));
        let tree = git.write_tree(scratch_index, &from, undone)?;
        if tree == git.line(&["rev-parse", &format!("{from}^{{tree}}")])? {
            return Ok(None);
        }
        git.commit_tree(&tree, &[&from], "Undo a Dingo turn")?
    };
    Ok(Some(BranchMove {
        reference,
        from,
        to,
    }))
}

impl BranchMove {
    /// Git refuses the move when the branch is no longer at `from`.
    fn command<'a>(&'a self, from: &'a str, to: &'a str) -> Vec<&'a str> {
        let mut args = vec!["update-ref", "-m", "dingo: undo"];
        if self.reference == "HEAD" {
            args.push("--no-deref");
        }
        args.extend([self.reference.as_str(), to, from]);
        args
    }
}

/// Git's own lock on the index, with the updated index ready to take its place.
struct LockedIndex {
    index: PathBuf,
    lock: PathBuf,
}

/// Prepares an index in which nothing of the undone turns is staged. What the user staged
/// stays, and so does every other entry.
fn lock_index(
    git: Git,
    branch: &Option<BranchMove>,
    plan: &Plan,
    scratch: &Scratch,
) -> Result<LockedIndex, WorkspaceError> {
    let index = git_path(git.dir(), "index")?;
    let mut lock = index.clone().into_os_string();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return refused(format!("git is busy ({} exists)", lock.display()));
        }
        Err(err) => return Err(err.into()),
    }
    let locked = LockedIndex { index, lock };
    if !locked.index.exists() {
        return Ok(locked);
    }

    let head = git.head()?;
    let old = git.tree(&head)?;
    let new = match branch {
        Some(branch) => git.tree(&branch.to)?,
        None => old.clone(),
    };
    let staged = staged_entries(git)?;
    let paths: BTreeSet<&RepoPath> = plan.keys().chain(old.keys()).chain(new.keys()).collect();
    let mut updates = Vec::new();
    for path in paths {
        let Some(staged) = staged.get(path).map_or(Some(None), |entry| {
            // An unmerged path belongs to a merge the user is in.
            entry.as_ref().map(Some)
        }) else {
            continue;
        };
        let (old, new) = (old.get(path), new.get(path));
        let left_by_turn = plan
            .get(path)
            .is_some_and(|planned| staged == planned.after.as_ref());
        if staged != new && (staged == old || left_by_turn) {
            updates.push((path, new));
        }
    }
    let copy = scratch.join("new-index");
    fs::copy(&locked.index, &copy)?;
    if !updates.is_empty() {
        git.with_index(&copy).update_index(updates)?;
    }
    fs::copy(&copy, &locked.lock)?;
    Ok(locked)
}

/// The index entries of the work tree; `None` for a path with a merge conflict.
fn staged_entries(git: Git) -> Result<BTreeMap<RepoPath, Option<Entry>>, WorkspaceError> {
    let out = git.bytes(&["ls-files", "-s", "-z"], &[])?;
    let mut staged = BTreeMap::new();
    for (meta, path) in records(&out).filter_map(|record| split_once(record, b'\t')) {
        if let [mode, oid, stage] = meta.split(' ').collect::<Vec<_>>()[..] {
            let entry = (stage == "0").then(|| super::git::entry(mode, oid));
            staged.insert(path, entry);
        }
    }
    Ok(staged)
}

impl LockedIndex {
    fn commit(mut self) -> Result<(), WorkspaceError> {
        if self.index.exists() {
            fs::rename(&self.lock, &self.index)?;
            // The next lock at that path is someone else's.
            self.lock.clear();
        }
        Ok(())
    }
}

impl Drop for LockedIndex {
    fn drop(&mut self) {
        if !self.lock.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.lock);
        }
    }
}

/// Saves the exact files about to be replaced as a commit on top of the current one, and
/// returns its ref.
fn save_replaced(
    git: Git,
    swaps: &[Swap],
    branch: &Option<BranchMove>,
    scratch_index: &Path,
) -> Result<Option<String>, WorkspaceError> {
    if swaps.is_empty() && branch.is_none() {
        return Ok(None);
    }
    let replaced: Entries = swaps
        .iter()
        .filter_map(|swap| Some((swap.path.clone(), swap.old.as_ref()?.0.clone())))
        .collect();
    let head = git.head()?;
    let private = git.with_index(scratch_index);
    private.line(&["read-tree", "--empty"])?;
    private.update_index(replaced.iter().map(|(path, entry)| (path, Some(entry))))?;
    let tree = private.line(&["write-tree"])?;
    let commit = git.commit_tree(&tree, &[&head], "dingo: files an undo replaced")?;
    let name = format!("{TRASH_PREFIX}{:013}-{}", now_ms(), Uuid::new_v4());
    git.line(&["update-ref", &name, &commit])?;
    Ok(Some(name))
}

fn prune_trash(git: Git) {
    let pattern = format!("{TRASH_PREFIX}*");
    let names = git.lines(&["for-each-ref", "--format=%(refname)", &pattern]);
    for name in names.unwrap_or_default().iter().rev().skip(TRASH_KEPT) {
        let _ = git.line(&["update-ref", "-d", name]);
    }
}

/// The file moves of an undo under way, so that they can be taken back.
struct MovedFiles<'a> {
    root: &'a Path,
    done: Vec<Step>,
}

enum Step {
    Moved { from: PathBuf, to: PathBuf },
    MadeDir(PathBuf),
    RemovedDir(PathBuf),
}

impl<'a> MovedFiles<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            done: Vec::new(),
        }
    }

    /// Moves the current files to `replaced` and the ones in `restored` into their place.
    fn swap(
        &mut self,
        swaps: &[Swap],
        restored: &Path,
        replaced: &Path,
    ) -> Result<(), WorkspaceError> {
        fs::create_dir(replaced)?;
        for (n, swap) in swaps.iter().enumerate() {
            let path = to_path(&swap.path);
            self.swap_one(swap, &restored.join(&path), &replaced.join(n.to_string()))
                .or_else(|err| {
                    let name = listed([&swap.path]);
                    refused(format!("{name} could not be replaced ({err})"))
                })?;
        }
        for swap in swaps {
            self.remove_empty_parents(&self.root.join(to_path(&swap.path)));
        }
        Ok(())
    }

    fn swap_one(&mut self, swap: &Swap, new: &Path, replaced: &Path) -> io::Result<()> {
        let place = self.root.join(to_path(&swap.path));
        let current = fs::symlink_metadata(&place)
            .ok()
            .filter(|meta| !meta.is_dir());
        let expected = swap.old.as_ref().and_then(|(_, stamp)| stamp.clone());
        if current.as_ref().map(Stamp::of) != expected {
            return Err(io::Error::other("it is being changed right now"));
        }
        if swap.new {
            if let Some(current) = current.as_ref().filter(|meta| meta.is_file()) {
                keep_permissions(current, new, swap.same_mode)?;
            }
        }
        if current.is_some() {
            self.rename(&place, replaced)?;
        }
        if swap.new {
            self.remove_empty_dirs(&place)?;
            self.make_parents(&place)?;
            self.rename(new, &place)?;
        }
        Ok(())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        move_file(from, to)?;
        self.done.push(Step::Moved {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
        Ok(())
    }

    fn make_parents(&mut self, path: &Path) -> io::Result<()> {
        let missing: Vec<&Path> = path
            .ancestors()
            .skip(1)
            .take_while(|dir| !dir.exists())
            .collect();
        for dir in missing.into_iter().rev() {
            fs::create_dir(dir)?;
            self.done.push(Step::MadeDir(dir.to_path_buf()));
        }
        Ok(())
    }

    /// Removes the directory `dir` if it holds nothing but directories.
    fn remove_empty_dirs(&mut self, dir: &Path) -> io::Result<()> {
        if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        for child in fs::read_dir(dir)? {
            self.remove_empty_dirs(&child?.path())?;
        }
        self.remove_dir(dir)
    }

    fn remove_empty_parents(&mut self, path: &Path) {
        let mut dir = path.parent();
        while let Some(parent) = dir.filter(|dir| *dir != self.root) {
            if parent.exists() && self.remove_dir(parent).is_err() {
                return;
            }
            dir = parent.parent();
        }
    }

    fn remove_dir(&mut self, dir: &Path) -> io::Result<()> {
        fs::remove_dir(dir)?;
        self.done.push(Step::RemovedDir(dir.to_path_buf()));
        Ok(())
    }

    fn put_back(&mut self) -> io::Result<()> {
        while let Some(step) = self.done.pop() {
            match step {
                Step::Moved { from, to } => move_file(&to, &from)?,
                Step::MadeDir(dir) => fs::remove_dir(dir)?,
                Step::RemovedDir(dir) => fs::create_dir(dir)?,
            }
        }
        Ok(())
    }
}

/// Renames a file, or copies it when the two places are on different file systems.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let Err(err) = fs::rename(from, to) else {
        return Ok(());
    };
    // Written next to its place first, so `to` never holds half a file.
    let near = to.with_file_name(format!(".dingo-undo-{}", Uuid::new_v4()));
    let copied = copy_file(from, &near)
        .and_then(|()| fs::rename(&near, to))
        .and_then(|()| fs::remove_file(from).inspect_err(|_| drop(fs::remove_file(to))));
    copied.map_err(|_| {
        let _ = fs::remove_file(&near);
        err
    })
}

fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if fs::symlink_metadata(from)?.is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
    }
    fs::copy(from, to).map(drop)
}

/// Git stores only whether a file is executable. The rest comes from the file it replaces, so
/// a private file stays private.
#[cfg(unix)]
fn keep_permissions(current: &fs::Metadata, new: &Path, same_mode: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(new)?;
    if !meta.is_file() {
        return Ok(());
    }
    let mut mode = current.permissions().mode();
    if !same_mode {
        mode &= !0o111;
        if meta.permissions().mode() & 0o100 != 0 {
            mode |= (mode & 0o444) >> 2;
        }
    }
    fs::set_permissions(new, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn keep_permissions(_: &fs::Metadata, _: &Path, _same_mode: bool) -> io::Result<()> {
    Ok(())
}
