//! Takes the changes of recorded turns back, file by file.
//!
//! Everything is decided before the first file is touched. A file is put back only while it
//! still holds the exact bytes the last undone turn left; otherwise the whole undo is refused.
//! No other path is read, written, or removed. A failure halfway puts every file back, and so
//! does the next undo, turn, or daemon start when the process died; see [`super::swap`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::changes::{copy_with_time, git_path, recorded_turns, GitChange, RecordedTurn};
use super::exact::{Content, Held, LARGE};
use super::git::{
    ancestors, path_bytes, permissions, to_path, Entries, Entry, Git, OnDisk, RepoPath, Seen, Stamp,
};
use super::live_turns::LiveTurns;
use super::swap::{self, make_symlink, BranchMove, Swap, TakenBack, Undo};
use crate::process::try_lock_file_exclusive;
use crate::store::now_ms;
use crate::trust::printable;
use crate::workspace::{open_git_lock, WorkspaceError, MERGE_LOCK, WRITER_LOCK};

/// How long an undo waits for a turn or merge under way before it is refused.
const LOCK_WAIT: Duration = Duration::from_secs(3);

/// Where the content an undo replaces is kept, newest name last.
pub(super) const TRASH_PREFIX: &str = "refs/dingo/trash/undo-";
const TRASH_KEPT: usize = 50;

fn refused<T>(why: impl Into<String>) -> Result<T, WorkspaceError> {
    Err(WorkspaceError::RewindRefused(why.into()))
}

/// Up to five paths, safe to print.
pub(super) fn listed<'p>(paths: impl IntoIterator<Item = &'p RepoPath>) -> String {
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

/// The files that undoing the turns in `ends` would put back, newest turn first. `open` is the
/// snapshot before a turn that still runs. An error means that the undo would be refused.
pub(super) fn changed_files(
    dir: &Path,
    ends: &[String],
    open: Option<&str>,
) -> Result<Vec<String>, WorkspaceError> {
    let git = Git::at(dir);
    let mut turns = Vec::new();
    for end in ends {
        turns.extend(recorded_turns(git, end)?);
    }
    refuse_unclear_turns(git, &turns)?;
    let mut paths: BTreeSet<String> = turns
        .iter()
        .flat_map(|turn| turn.changes.keys())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    if let Some(start) = open {
        let quiet = ["-c", "core.quotePath=false"];
        let list = |args: &[&str]| git.lines(&[&quiet, args].concat());
        let known = list(&["ls-tree", "-r", "--name-only", "--full-tree", start])?;
        let new = list(&["ls-files", "--others", "--exclude-standard"])?;
        // An untracked file is in the snapshot, but not in the index that `diff` looks at.
        let differs = list(&["diff", "--name-only", "--no-ext-diff", start])?;
        paths.extend(differs.difference(&new).cloned());
        paths.extend(new.difference(&known).cloned());
    }
    Ok(paths.into_iter().collect())
}

/// A work tree no turn or merge of Dingo works in while this is held.
pub(crate) struct LockedWorkTree {
    dir: PathBuf,
    git_dir: PathBuf,
    live: LiveTurns,
    _writer: fs::File,
    _merge: fs::File,
}

/// What an undo does to one path.
#[derive(Debug, Default)]
struct Planned {
    /// `None` when the turns left the bytes on disk alone.
    on_disk: Option<Exact>,
    /// The same as git stores it, if git sees a difference.
    in_git: Option<GitChange>,
}

/// From the oldest state to restore to the newest one it expects.
#[derive(Debug, Clone)]
struct Exact {
    target: Option<Held>,
    left: Option<Held>,
    /// Nobody changed the file between two of the turns.
    unbroken: bool,
}

type Plan = BTreeMap<RepoPath, Planned>;

/// One file to take away, replace, or create.
#[derive(Debug)]
struct Restore {
    path: RepoPath,
    old: Option<(Entry, Stamp)>,
    /// The file to put there and its permission bits.
    new: Option<(Entry, u32)>,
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
        let live = LiveTurns::locked(&git_dir, live);
        swap::settle_locked(dir, &git_dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            git_dir,
            live,
            _writer: writer,
            _merge: merge,
        })
    }

    /// Undoes the turns that `ends` record, given newest first. Returns what the user has to
    /// know about an undo that worked.
    pub(crate) fn undo(self, ends: &[String]) -> Result<Option<String>, WorkspaceError> {
        let git = Git::at(&self.dir);
        let mut turns = Vec::new();
        for end in ends {
            turns.extend(recorded_turns(git, end)?);
        }
        if turns.is_empty() {
            return Ok(None);
        }
        refuse_unclear_turns(git, &turns)?;
        let plan = plan(&turns);
        let restores = self.restores(&plan)?;

        let mut undo = Undo::prepare(&self.dir, &self.git_dir)?;
        let prepared = || -> Result<_, WorkspaceError> {
            let swaps = write_new_files(git, &undo, &restores)?;
            let branch = plan_branch(git, &turns, &plan, &undo.scratch("tree-index"))?;
            let trash = save_replaced(git, &restores, &branch, &undo.scratch("trash-index"))?;
            Ok((swaps, branch, trash))
        };
        let (swaps, branch, trash) = match prepared() {
            Ok(prepared) => prepared,
            Err(err) => {
                undo.discard(&TakenBack::default());
                return Err(err);
            }
        };

        let new_index = undo.new_index();
        let apply = || -> Result<(), WorkspaceError> {
            self.live.mark_shared()?;
            undo.start(swaps, branch.clone(), trash)?;
            write_index(git, branch.as_ref(), &plan, &new_index)?;
            undo.apply()?;
            Ok(undo.commit()?)
        };
        if let Err(err) = apply() {
            return Err(take_back(undo, err));
        }
        prune_trash(git);
        Ok(match undo.clean_up() {
            Ok(None) => None,
            Ok(Some(kept)) => Some(format!(
                "a program wrote to a file while it was replaced; that version is in {}",
                kept.display()
            )),
            Err(err) => Some(format!(
                "the files are back, but the cleanup failed and is tried again on the next turn ({err})"
            )),
        })
    }

    /// Compares the plan with the disk. Any file that is not as the turns left it refuses the
    /// undo, except one that is already back to its old state.
    fn restores(&self, plan: &Plan) -> Result<Vec<Restore>, WorkspaceError> {
        let changed = || {
            plan.iter()
                .filter_map(|(path, p)| Some((path, p.on_disk.as_ref()?)))
        };
        let seen = Git::at(&self.dir).look(changed().map(|(path, _)| path), false)?;
        let holds = |seen: &Seen, held: &Option<Held>| match (&seen.on_disk, held) {
            (OnDisk::Missing | OnDisk::Dir, None) => true,
            (OnDisk::File(entry), Some(held)) => held.kept() == Some(entry),
            _ => false,
        };
        let mut conflicts = BTreeSet::new();
        let (mut too_large, mut unreadable) = (BTreeSet::new(), BTreeSet::new());
        let mut restores = Vec::new();
        for (path, planned) in changed() {
            let now = &seen[path];
            if holds(now, &planned.target) {
                continue;
            }
            let mut ends = [&planned.target, &planned.left].into_iter().flatten();
            if let Some(held) = ends.find(|held| held.kept().is_none()) {
                match held.content {
                    Content::TooLarge => too_large.insert(path.clone()),
                    _ => unreadable.insert(path.clone()),
                };
                continue;
            }
            if !planned.unbroken || !holds(now, &planned.left) {
                conflicts.insert(path.clone());
                continue;
            }
            let old = match (&now.on_disk, &now.meta) {
                (OnDisk::File(entry), Some(meta)) => Some((entry.clone(), meta)),
                _ => None,
            };
            let new = planned.target.as_ref().and_then(|target| {
                let now = old.as_ref().map(|(_, meta)| permissions(meta));
                let mode = new_mode(now, planned.left.as_ref(), target);
                Some((target.kept()?.clone(), mode))
            });
            restores.push(Restore {
                path: path.clone(),
                old: old.map(|(entry, meta)| (entry, Stamp::of(meta))),
                new,
            });
        }
        // Files go before others take their place.
        restores.sort_by_key(|restore| restore.new.is_some());
        let leaving: HashSet<&[u8]> = restores
            .iter()
            .filter(|restore| restore.old.is_some())
            .map(|restore| restore.path.as_slice())
            .collect();
        for restore in restores.iter().filter(|restore| restore.new.is_some()) {
            self.find_obstacles(&restore.path, &leaving, &mut conflicts)?;
        }
        if !conflicts.is_empty() {
            return refused(format!(
                "changed since the turn ended: {}. Move your version away and put back what the turn left, then undo again",
                listed(&conflicts)
            ));
        }
        let without_copy = |why: &str, paths: &BTreeSet<RepoPath>| {
            refused(format!(
                "{why}: {}. Put back what was there before the turn, or delete the file if it is new, then undo again",
                listed(paths)
            ))
        };
        if !too_large.is_empty() {
            let why = format!("too large to keep a copy (over {} MB)", LARGE >> 20);
            return without_copy(&why, &too_large);
        }
        if !unreadable.is_empty() {
            return without_copy("not readable when the turn was recorded", &unreadable);
        }
        Ok(restores)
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

/// Takes a failed undo back and says why it failed and what is left of it.
fn take_back(undo: Undo, err: WorkspaceError) -> WorkspaceError {
    let left = undo.take_back();
    if !left.stuck.is_empty() {
        return WorkspaceError::Io(io::Error::other(format!(
            "the undo failed ({err}) and could not be taken back yet ({}). Dingo tries again on the next undo or turn; until then {}",
            left.stuck.join("; "),
            undo.whereabouts()
        )));
    }
    match undo.discard(&left) {
        None => err,
        Some(kept) => WorkspaceError::Io(io::Error::other(format!(
            "the undo was taken back ({err}). A version of a file that somebody saved meanwhile is in {}",
            kept.display()
        ))),
    }
}

/// Writes the files to restore, byte for byte, to where the swap expects them.
fn write_new_files(
    git: Git,
    undo: &Undo,
    restores: &[Restore],
) -> Result<Vec<Swap>, WorkspaceError> {
    let new = || {
        let restores = restores.iter().enumerate();
        restores.filter_map(|(n, restore)| Some((undo.incoming(n), restore.new.as_ref()?)))
    };
    let blobs: Vec<(&str, PathBuf)> = new()
        .map(|(at, (entry, _))| (entry.oid.as_str(), at))
        .collect();
    git.write_blobs(&blobs)
        .or_else(|err| refused(format!("the old files cannot be read from git ({err})")))?;
    for (at, (entry, mode)) in new() {
        if entry.mode == "120000" {
            let target = to_path(&fs::read(&at)?);
            fs::remove_file(&at)?;
            make_symlink(&target, &at)?;
        } else {
            set_permissions(&at, *mode)?;
        }
    }
    let swap = |(n, restore): (usize, &Restore)| Swap {
        path: restore.path.clone(),
        old: restore.old.as_ref().map(|(_, stamp)| stamp.clone()),
        new: restore
            .new
            .as_ref()
            .and_then(|_| Stamp::at(&undo.incoming(n))),
    };
    Ok(restores.iter().enumerate().map(swap).collect())
}

/// The permission bits of a file to restore. They come from before the turn, unless the user
/// changed them after it.
fn new_mode(now: Option<u32>, left: Option<&Held>, target: &Held) -> u32 {
    let (Some(now), Some(left)) = (now, left) else {
        return target.mode;
    };
    if now == left.mode {
        return target.mode;
    }
    match (left.mode & 0o100, target.mode & 0o100) {
        (left, target) if left == target => now,
        (_, 0) => now & !0o111,
        _ => now | (now & 0o444) >> 2,
    }
}

#[cfg(unix)]
fn set_permissions(at: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(at, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_permissions(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

/// Some turns hold changes that cannot be told from other people's.
fn refuse_unclear_turns(git: Git, turns: &[RecordedTurn]) -> Result<(), WorkspaceError> {
    for turn in turns {
        if turn.shared && !turn.changes.is_empty() {
            return refused(format!(
                "another session worked in {} during the turn, so its changes cannot be told apart. They are among: {}. Compare with `git diff {} -- <file>`",
                git.dir().display(),
                listed(turn.changes.keys()),
                turn.start.get(..8).unwrap_or(&turn.start)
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
            let planned: &mut Planned = plan.entry(path.clone()).or_default();
            if let Some(older) = &change.in_git {
                let in_git = planned.in_git.get_or_insert_with(|| older.clone());
                in_git.before = older.before.clone();
            }
            if (&change.was, &change.is) == (&None, &None) {
                continue;
            }
            match &mut planned.on_disk {
                None => {
                    planned.on_disk = Some(Exact {
                        target: change.was.clone(),
                        left: change.is.clone(),
                        unbroken: true,
                    });
                }
                Some(newer) => {
                    newer.unbroken &= is_same(&newer.target, &change.is);
                    newer.target = change.was.clone();
                }
            }
        }
    }
    plan
}

/// Whether two turns saw the same bytes. Nobody can tell for a file without a copy.
fn is_same(a: &Option<Held>, b: &Option<Held>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.kept().is_some() && a.content == b.content,
        (a, b) => a.is_none() && b.is_none(),
    }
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
            .filter_map(|(path, planned)| Some((path, planned.in_git.as_ref()?)))
            .filter(|(path, in_git)| committed.get(*path) == in_git.after.as_ref())
            .map(|(path, in_git)| (path, in_git.before.as_ref()));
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

/// Prepares an index in which nothing of the undone turns is staged, as the file `to`. What
/// the user staged stays, and so does every other entry. The index must be locked.
fn write_index(
    git: Git,
    branch: Option<&BranchMove>,
    plan: &Plan,
    to: &Path,
) -> Result<(), WorkspaceError> {
    let index = git_path(git.dir(), "index")?;
    if !index.exists() {
        return Ok(());
    }
    let old = git.tree(&git.head()?)?;
    let new = match branch {
        Some(branch) => git.tree(&branch.to)?,
        None => old.clone(),
    };
    let staged = git.staged()?;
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
        let in_git = plan.get(path).and_then(|planned| planned.in_git.as_ref());
        let left_by_turn = in_git.is_some_and(|in_git| staged == in_git.after.as_ref());
        if staged != new && (staged == old || left_by_turn) {
            updates.push((path, new));
        }
    }
    if !updates.is_empty() {
        let draft = to.with_extension("draft");
        copy_with_time(&index, &draft)?;
        git.with_index(&draft).update_index(updates)?;
        fs::rename(&draft, to)?;
    }
    Ok(())
}

/// Saves the exact files about to be replaced as a commit on top of the current one, and
/// returns its ref.
fn save_replaced(
    git: Git,
    restores: &[Restore],
    branch: &Option<BranchMove>,
    scratch_index: &Path,
) -> Result<Option<String>, WorkspaceError> {
    if restores.is_empty() && branch.is_none() {
        return Ok(None);
    }
    let replaced: Entries = restores
        .iter()
        .filter_map(|restore| Some((restore.path.clone(), restore.old.as_ref()?.0.clone())))
        .collect();
    let head = git.head()?;
    let tree = git.tree_of(scratch_index, &replaced)?;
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
