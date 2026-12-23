//! What one turn changed in a git work tree.
//!
//! A turn is recorded as two commits that no branch contains. The first snapshots the whole
//! work tree before the turn. The second lists only the files that differ after it, in three
//! directories:
//!
//! - `before/`: the file before the turn, as git stores it;
//! - `after/`: the file after the turn, as git stores it;
//! - `disk/`: the exact bytes the turn left on disk, before any line-ending or LFS filter.
//!
//! Turns without a user message count to the turn before them, so one checkpoint can hold a
//! chain of such pairs. The checkpoint's ref names the newest commit, which reaches the rest.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::git::{ancestors, entry, records, split_once, Entry, Git, OnDisk, RepoPath, Scratch};
use super::live_turns::LiveTurn;
use crate::workspace::{detect_git_repo, WorkspaceError};

/// Where a turn may write, which decides whose changes the diff can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    /// The run may not write files, so whatever changes meanwhile is someone else's.
    Nothing,
    /// A worktree Dingo created. Its writer lock keeps other runs out.
    DingoWorktree,
    /// The user's own checkout, which other sessions and the user also work in.
    UserCheckout,
}

/// A changed file. `None` stands for no file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Change {
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    pub disk: Option<Entry>,
}

/// A finished turn read back from its commits.
#[derive(Debug)]
pub(super) struct RecordedTurn {
    /// Snapshot of the whole work tree before the turn.
    pub start: String,
    pub head_before: String,
    pub head_after: String,
    /// Ref `HEAD` pointed at after the turn, or `HEAD` when it was detached.
    pub branch: String,
    pub in_dingo_worktree: bool,
    /// Another session worked in the same directory meanwhile.
    pub shared: bool,
    pub changes: BTreeMap<RepoPath, Change>,
}

/// Settings of the user that would make a private snapshot incomplete, slow, or fail.
const SNAPSHOT_CONFIG: [&str; 10] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.safecrlf=false",
    "-c",
    "advice.addEmbeddedRepo=false",
];

/// A turn under way.
pub(crate) struct OpenTurn {
    pub(crate) work_tree: PathBuf,
    /// The snapshot before the turn.
    pub(crate) start: String,
    ref_name: String,
    head: String,
    branch: String,
    writes: Writes,
    /// Files and directories that existed before the turn without being in the snapshot:
    /// ignored ones, nested repositories, unreadable ones. Their old content is unknown.
    unknown: HashSet<RepoPath>,
    /// Holds the private index. The snapshot after the turn continues on it, so a file that
    /// was untracked before stays visible when the turn makes git ignore it.
    scratch: Scratch,
    live: Option<LiveTurn>,
}

impl OpenTurn {
    /// Snapshots the work tree around `dir`. `previous` is the end of the turn this one counts
    /// to, if it is not a turn of its own.
    pub(crate) fn begin(
        dir: &Path,
        ref_name: &str,
        writes: Writes,
        previous: Option<&str>,
    ) -> Result<Self, WorkspaceError> {
        let Some(repo) = detect_git_repo(dir) else {
            return Err(WorkspaceError::NotAGitRepo(dir.to_path_buf()));
        };
        let (work_tree, head) = (repo.repo_root, repo.base_commit);
        let git = Git::at(&work_tree);
        let git_dir = PathBuf::from(git.line(&["rev-parse", "--absolute-git-dir"])?);
        let live = match writes {
            Writes::Nothing => None,
            _ => Some(LiveTurn::sign_in(&git_dir)?),
        };
        let scratch = Scratch::new_in(&env::temp_dir())?;
        let index = scratch.join("index");
        let git = git.with_index(&index);
        // The user's index knows which files are unchanged, which saves hashing them again.
        let users_index = work_tree.join(git_path(&work_tree, "index")?);
        if let Err(err) = copy_with_time(&users_index, &index) {
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err.into());
            }
            git.line(&["read-tree", "HEAD"])?;
        }
        let complete = add_all(git)?;
        let others = [
            "ls-files",
            "-z",
            "--others",
            "--directory",
            "--no-empty-directory",
        ];
        let mut unknown: HashSet<RepoPath> = records(&git.bytes(&others, &[])?)
            .map(|path| path.strip_suffix(b"/").unwrap_or(path).to_vec())
            .collect();
        if !complete {
            let stale = git.bytes(&["diff-files", "-z", "--name-only"], &[])?;
            unknown.extend(records(&stale).map(<[u8]>::to_vec));
        }
        let tree = git.line(&["write-tree"])?;
        let mut parents = vec![head.as_str()];
        parents.extend(previous);
        let start = git.commit_tree(&tree, &parents, "dingo: files before a turn")?;
        git.line(&["update-ref", ref_name, &start])?;
        Ok(Self {
            start,
            ref_name: ref_name.to_owned(),
            branch: git.head_ref(),
            head,
            writes,
            unknown,
            scratch,
            live,
            work_tree: work_tree.clone(),
        })
    }

    /// Records what changed since [`Self::begin`] and returns the commit that lists it.
    pub(crate) fn finish(self) -> Result<String, WorkspaceError> {
        let index = self.scratch.join("index");
        let git = Git::at(&self.work_tree).with_index(&index);
        let (changes, head, branch) = match self.writes {
            Writes::Nothing => (BTreeMap::new(), self.head.clone(), self.branch.clone()),
            _ => (self.changes(git)?, git.head()?, git.head_ref()),
        };
        let shared = self.live.as_ref().is_some_and(LiveTurn::was_shared);

        let mut listed = BTreeMap::new();
        for (path, change) in &changes {
            let states = [
                ("before/", &change.before),
                ("after/", &change.after),
                ("disk/", &change.disk),
            ];
            for (dir, state) in states {
                if let Some(state) = state {
                    listed.insert([dir.as_bytes(), path].concat(), state.clone());
                }
            }
        }
        let list_index = self.scratch.join("list");
        let git = Git::at(&self.work_tree).with_index(&list_index);
        git.line(&["read-tree", "--empty"])?;
        git.update_index(listed.iter().map(|(path, entry)| (path, Some(entry))))?;
        let tree = git.line(&["write-tree"])?;
        let message = format!(
            "dingo: files a turn changed\n\nHead: {head}\nBranch: {branch}\nDingo-Worktree: {}\nShared: {shared}",
            self.writes == Writes::DingoWorktree,
        );
        let end = git.commit_tree(&tree, &[&self.start], &message)?;
        git.line(&["update-ref", &self.ref_name, &end])?;
        Ok(end)
    }

    fn changes(&self, git: Git) -> Result<BTreeMap<RepoPath, Change>, WorkspaceError> {
        add_all(git)?;
        let tree = git.line(&["write-tree"])?;
        let diff = ["diff-tree", "-r", "-z", "--ignore-submodules=none"];
        let args = [&diff[..], &[self.start.as_str(), tree.as_str()]].concat();
        let out = git.bytes(&args, &[])?;
        let mut changes = BTreeMap::new();
        let mut repositories = HashSet::new();
        let mut fields = records(&out);
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            // `:<old mode> <new mode> <old id> <new id> <status>`
            let meta = String::from_utf8_lossy(meta).into_owned();
            let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old, new, _status] = meta[..] else {
                continue;
            };
            if [old_mode, new_mode].contains(&super::git::GITLINK) {
                repositories.insert(path.to_vec());
            }
            let state = |mode: &str, oid| (mode != "000000").then(|| entry(mode, oid));
            let change = Change {
                before: state(old_mode, old),
                after: state(new_mode, new),
                disk: None,
            };
            changes.insert(path.to_vec(), change);
        }
        // A file in a place with unknown old content may have been there before.
        changes.retain(|path, _| {
            let mut places = std::iter::once(path.as_slice()).chain(ancestors(path));
            !places.any(|place| self.unknown.contains(place) || repositories.contains(place))
        });
        for (path, seen) in git.look(changes.keys().cloned().collect::<Vec<_>>().iter(), true)? {
            match seen.on_disk {
                OnDisk::Missing | OnDisk::Dir => {}
                OnDisk::File(entry) => changes.entry(path).or_default().disk = Some(entry),
                OnDisk::Other => drop(changes.remove(&path)),
            }
        }
        Ok(changes)
    }
}

/// The turns a checkpoint's newest commit reaches, newest first.
pub(super) fn recorded_turns(git: Git, newest: &str) -> Result<Vec<RecordedTurn>, WorkspaceError> {
    let mut turns = Vec::new();
    let mut next = Some(newest.to_owned());
    while let Some(end) = next.take() {
        let (parents, message) = commit(git, &end)?;
        let field = |name: &str| {
            let value = message.lines().find_map(|line| line.strip_prefix(name));
            value.map(str::to_owned).ok_or_else(|| unreadable(&end))
        };
        let start = parents.first().ok_or_else(|| unreadable(&end))?.clone();
        let mut before_turn = commit(git, &start)?.0.into_iter();
        let head_before = before_turn.next().ok_or_else(|| unreadable(&start))?;
        next = before_turn.next();
        let mut changes: BTreeMap<RepoPath, Change> = BTreeMap::new();
        for (path, entry) in git.tree(&end)? {
            let Some((dir, path)) = split_once(&path, b'/') else {
                return Err(unreadable(&end));
            };
            let change = changes.entry(path).or_default();
            match dir {
                "before" => change.before = Some(entry),
                "after" => change.after = Some(entry),
                "disk" => change.disk = Some(entry),
                _ => return Err(unreadable(&end)),
            }
        }
        turns.push(RecordedTurn {
            start,
            head_before,
            head_after: field("Head: ")?,
            branch: field("Branch: ")?,
            in_dingo_worktree: field("Dingo-Worktree: ")? == "true",
            shared: field("Shared: ")? == "true",
            changes,
        });
    }
    Ok(turns)
}

/// Parents and message of a commit.
fn commit(git: Git, sha: &str) -> Result<(Vec<String>, String), WorkspaceError> {
    let text = git.line(&["cat-file", "commit", sha])?;
    let (header, message) = text.split_once("\n\n").ok_or_else(|| unreadable(sha))?;
    let parents = header
        .lines()
        .filter_map(|line| line.strip_prefix("parent "));
    Ok((parents.map(str::to_owned).collect(), message.to_owned()))
}

fn unreadable(sha: &str) -> WorkspaceError {
    WorkspaceError::RewindRefused(format!("the record of the turn ({sha}) is unreadable"))
}

/// Stages every file of the work tree in the private index. `false` when git had to skip some.
fn add_all(git: Git) -> Result<bool, WorkspaceError> {
    let args = [&SNAPSHOT_CONFIG[..], &["add", "-A", "--ignore-errors"]].concat();
    let output = git.output(&args, &[])?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(WorkspaceError::GitFailed {
            action: "add".to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }),
    }
}

pub(super) fn git_path(work_tree: &Path, name: &str) -> Result<PathBuf, WorkspaceError> {
    let path = Git::at(work_tree).line(&["rev-parse", "--git-path", name])?;
    Ok(work_tree.join(path))
}

/// Git compares file times with the index's own to notice files changed right after it was
/// written, so the copy keeps that time.
fn copy_with_time(from: &Path, to: &Path) -> io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::copy(from, to)?;
    fs::OpenOptions::new()
        .write(true)
        .open(to)?
        .set_modified(modified)
}
