//! What one turn changed in a git work tree.
//!
//! A turn is recorded as two commits that no branch contains. The first snapshots the work
//! tree before the turn the way git stores it. The second lists only the files that differ
//! after it, in four directories:
//!
//! - `before/` and `after/`: the file as git stores it, when git sees a difference;
//! - `was/<mode>/` and `is/<mode>/`: the exact bytes on disk before and after the turn, with
//!   the permission bits. A file without a copy is under `was/large/` or `was/unreadable/`.
//!
//! Turns without a user message count to the turn before them, so one checkpoint can hold a
//! chain of such pairs. The checkpoint's ref names the newest commit, which reaches the rest.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::exact::{self, Content, Files, Held};
use super::git::{
    ancestors, entry, records, split_once, Entries, Entry, Git, RepoPath, Scratch, Stamp, GITLINK,
};
use super::live_turns::LiveTurn;
use super::swap;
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
    /// The difference git sees, if any.
    pub in_git: Option<GitChange>,
    /// The exact file before and after the turn. Both are `None` when its bytes are the same.
    pub was: Option<Held>,
    pub is: Option<Held>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct GitChange {
    pub before: Option<Entry>,
    pub after: Option<Entry>,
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

/// Stands in a snapshot for a large file that git does not hold.
const PLACEHOLDER: &str = "This file was too large for Dingo to keep a copy.\n";

/// Names the commit a start continues from.
const PREVIOUS: &str = "Previous: ";

/// A turn under way.
pub(crate) struct OpenTurn {
    pub(crate) work_tree: PathBuf,
    /// The snapshot before the turn.
    pub(crate) start: String,
    ref_name: String,
    git_dir: PathBuf,
    head: String,
    branch: String,
    writes: Writes,
    files: Files,
    /// Files and directories that existed before the turn without being in the snapshot:
    /// ignored ones, nested repositories, unreadable new ones. Their old content is unknown.
    unknown: HashSet<RepoPath>,
    /// Holds the private index. The snapshot after the turn continues on it, so a file that
    /// was untracked before stays visible when the turn makes git ignore it.
    scratch: Scratch,
    live: Option<LiveTurn>,
}

/// A recorded turn.
pub(crate) struct ClosedTurn {
    /// The commit that lists what the turn changed.
    pub(crate) end: String,
    /// Changed files Dingo has no copy of, from before the turn or after it.
    pub(crate) without_copy: BTreeSet<RepoPath>,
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
            return Err(WorkspaceError::RewindRefused(format!(
                "{} is not a git repository, or has no commit yet",
                dir.display()
            )));
        };
        let (work_tree, head) = (repo.repo_root, repo.base_commit);
        let git = Git::at(&work_tree);
        let git_dir = PathBuf::from(git.line(&["rev-parse", "--absolute-git-dir"])?);
        swap::settle(&work_tree, &git_dir)?;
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
        add_all(git)?;
        let others = [
            "ls-files",
            "-z",
            "--others",
            "--directory",
            "--no-empty-directory",
        ];
        let unknown: HashSet<RepoPath> = records(&git.bytes(&others, &[])?)
            .map(|path| path.strip_suffix(b"/").unwrap_or(path).to_vec())
            .collect();
        let staged = match writes {
            Writes::Nothing => Entries::new(),
            _ => staged_files(git)?,
        };
        let mut files = exact::files(git, &git_dir, &staged, staged.keys())?;
        let converted = scratch.join("converted");
        let mut exact = keep_converted(git, &converted, &head, &staged, &files);
        if exact.is_err() {
            exact::forget(&git_dir)?;
            files = exact::files(git, &git_dir, &staged, staged.keys())?;
            exact = keep_converted(git, &converted, &head, &staged, &files);
        }
        let exact = exact?;

        let tree = git.line(&["write-tree"])?;
        let mut parents = vec![head.as_str()];
        parents.extend(exact.as_deref());
        parents.extend(previous);
        let mut message = "dingo: files before a turn\n".to_owned();
        if let Some(previous) = previous {
            message.push_str(&format!("\n{PREVIOUS}{previous}\n"));
        }
        let start = git.commit_tree(&tree, &parents, &message)?;
        git.line(&["update-ref", ref_name, &start])?;
        Ok(Self {
            start,
            ref_name: ref_name.to_owned(),
            branch: git.head_ref(),
            head,
            writes,
            files,
            unknown,
            scratch,
            live,
            git_dir,
            work_tree: work_tree.clone(),
        })
    }

    /// Whether something changed since [`Self::begin`]. [`Self::finish`] looks again.
    pub(crate) fn has_changes(&self) -> Result<bool, WorkspaceError> {
        if self.writes == Writes::Nothing {
            return Ok(false);
        }
        let index = self.scratch.join("index");
        let git = Git::at(&self.work_tree).with_index(&index);
        if git.head()? != self.head {
            return Ok(true);
        }
        add_all(git)?;
        let before = git.line(&["rev-parse", &format!("{}^{{tree}}", self.start)])?;
        Ok(git.line(&["write-tree"])? != before)
    }

    /// Records what changed since [`Self::begin`].
    pub(crate) fn finish(self) -> Result<ClosedTurn, WorkspaceError> {
        let index = self.scratch.join("index");
        let git = Git::at(&self.work_tree).with_index(&index);
        let (changes, head, branch) = match self.writes {
            Writes::Nothing => (BTreeMap::new(), self.head.clone(), self.branch.clone()),
            _ => (self.changes(git)?, git.head()?, git.head_ref()),
        };
        let shared = self.live.as_ref().is_some_and(LiveTurn::was_shared);

        // What stands for a file without a copy says nothing.
        let nothing = entry("100644", &store_text(git, "")?);
        let mut listed = Entries::new();
        let mut without_copy = BTreeSet::new();
        for (path, change) in &changes {
            let mut list = |dir: &str, entry: &Entry| {
                listed.insert([dir.as_bytes(), b"/", path].concat(), entry.clone());
            };
            let in_git = change.in_git.as_ref();
            if let Some(before) = in_git.and_then(|git| git.before.as_ref()) {
                list("before", before);
            }
            if let Some(after) = in_git.and_then(|git| git.after.as_ref()) {
                list("after", after);
            }
            for (when, held) in [("was", &change.was), ("is", &change.is)] {
                let Some(Held { content, mode }) = held else {
                    continue;
                };
                match content {
                    Content::Kept(entry) => list(&format!("{when}/{mode:o}"), entry),
                    Content::TooLarge => list(&format!("{when}/large"), &nothing),
                    Content::Unreadable => list(&format!("{when}/unreadable"), &nothing),
                }
                if !matches!(content, Content::Kept(_)) {
                    without_copy.insert(path.clone());
                }
            }
        }
        let tree = git.tree_of(&self.scratch.join("list"), &listed)?;
        let message = format!(
            "dingo: files a turn changed\n\nHead: {head}\nBranch: {branch}\nDingo-Worktree: {}\nShared: {shared}",
            self.writes == Writes::DingoWorktree,
        );
        let end = git.commit_tree(&tree, &[&self.start], &message)?;
        git.line(&["update-ref", &self.ref_name, &end])?;
        Ok(ClosedTurn { end, without_copy })
    }

    fn changes(&self, git: Git) -> Result<BTreeMap<RepoPath, Change>, WorkspaceError> {
        add_all(git)?;
        let staged = staged_files(git)?;
        let mut repositories: HashSet<RepoPath> = gitlinks(&staged);
        let mut changes = BTreeMap::<RepoPath, Change>::new();
        let tree = git.line(&["write-tree"])?;
        let diff = ["diff-tree", "-r", "-z", "--ignore-submodules=none"];
        let args = [&diff[..], &[self.start.as_str(), tree.as_str()]].concat();
        let out = git.bytes(&args, &[])?;
        let mut fields = records(&out);
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            // `:<old mode> <new mode> <old id> <new id> <status>`
            let meta = String::from_utf8_lossy(meta).into_owned();
            let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old, new, _status] = meta[..] else {
                continue;
            };
            if [old_mode, new_mode].contains(&GITLINK) {
                repositories.insert(path.to_vec());
            }
            let state = |mode: &str, oid| (mode != "000000").then(|| entry(mode, oid));
            let in_git = GitChange {
                before: state(old_mode, old),
                after: state(new_mode, new),
            };
            changes.entry(path.to_vec()).or_default().in_git = Some(in_git);
        }

        let mut files = exact::files(
            git,
            &self.git_dir,
            &staged,
            self.files
                .keys()
                .chain(staged.keys())
                .collect::<BTreeSet<_>>(),
        )?;
        for (path, (was, stamp)) in &self.files {
            let is = files.remove(path);
            if !is.as_ref().is_some_and(|is| is_unchanged((was, stamp), is)) {
                let change = changes.entry(path.clone()).or_default();
                change.was = Some(was.clone());
                change.is = is.map(|(is, _)| is);
            }
        }
        for (path, (is, _)) in files {
            changes.entry(path).or_default().is = Some(is);
        }
        // A file in a place with unknown old content may have been there before.
        changes.retain(|path, _| {
            let mut places = std::iter::once(path.as_slice()).chain(ancestors(path));
            !places.any(|place| self.unknown.contains(place) || repositories.contains(place))
        });
        Ok(changes)
    }
}

/// Whether a file is as it was. Without a copy, only its times tell.
fn is_unchanged(was: (&Held, &Stamp), is: &(Held, Stamp)) -> bool {
    let same_content = matches!(was.0.content, Content::Kept(_)) && was.0.content == is.0.content;
    same_content || *was.1 == is.1
}

fn gitlinks(staged: &Entries) -> HashSet<RepoPath> {
    let links = staged.iter().filter(|(_, entry)| entry.mode == GITLINK);
    links.map(|(path, _)| path.clone()).collect()
}

/// Commits the exact bytes of the files git would store differently, so that git keeps them.
/// `None` when there are none.
fn keep_converted(
    git: Git,
    scratch_index: &Path,
    head: &str,
    staged: &Entries,
    files: &Files,
) -> Result<Option<String>, WorkspaceError> {
    let converted: Vec<(&RepoPath, &Entry)> = files
        .iter()
        .filter_map(|(path, (held, _))| Some((path, held.kept()?)))
        .filter(|(path, entry)| staged.get(*path) != Some(*entry))
        .collect();
    if converted.is_empty() {
        return Ok(None);
    }
    let tree = git.tree_of(scratch_index, converted)?;
    let message = "dingo: exact bytes of files that git converts";
    git.commit_tree(&tree, &[head], message).map(Some)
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
        let (before_turn, start_message) = commit(git, &start)?;
        let head_before = before_turn.first().ok_or_else(|| unreadable(&start))?;
        let mut lines = start_message.lines();
        next = lines.find_map(|line| Some(line.strip_prefix(PREVIOUS)?.to_owned()));
        let mut changes: BTreeMap<RepoPath, Change> = BTreeMap::new();
        for (path, entry) in git.tree(&end)? {
            let (dir, path) = split_once(&path, b'/').ok_or_else(|| unreadable(&end))?;
            if let "before" | "after" = dir {
                let change = changes.entry(path).or_default();
                let in_git = change.in_git.get_or_insert_with(GitChange::default);
                match dir {
                    "before" => in_git.before = Some(entry),
                    _ => in_git.after = Some(entry),
                }
                continue;
            }
            let (kind, path) = split_once(&path, b'/').ok_or_else(|| unreadable(&end))?;
            let (content, mode) = match kind {
                "large" => (Content::TooLarge, 0),
                "unreadable" => (Content::Unreadable, 0),
                mode => {
                    let mode = u32::from_str_radix(mode, 8).map_err(|_| unreadable(&end))?;
                    (Content::Kept(entry), mode)
                }
            };
            let held = Some(Held { content, mode });
            let change = changes.entry(path).or_default();
            match dir {
                "was" => change.was = held,
                "is" => change.is = held,
                _ => return Err(unreadable(&end)),
            }
        }
        turns.push(RecordedTurn {
            head_before: head_before.clone(),
            start,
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

/// Stages every file of the work tree in the private index of `git`, large untracked ones as
/// [`PLACEHOLDER`]. Git skips those it cannot read.
fn add_all(git: Git) -> Result<(), WorkspaceError> {
    let large = large_untracked(git)?;
    let mut args = [&SNAPSHOT_CONFIG[..], &["add", "-A", "--ignore-errors"]].concat();
    if git.is_set("core.sparseCheckout") {
        // An agent may write outside the part that is checked out.
        args.push("--sparse");
    }
    let mut pathspec = Vec::new();
    if !large.is_empty() {
        let text = store_text(git, PLACEHOLDER)?;
        let placeholder = entry("100644", &text);
        git.update_index(large.iter().map(|path| (path, Some(&placeholder))))?;
        pathspec.extend(b".\0");
        for path in &large {
            pathspec.extend(b":(exclude,literal)");
            pathspec.extend(path);
            pathspec.push(0);
        }
        args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
    }
    let output = git.output(&args, &pathspec)?;
    match output.status.code() {
        Some(0 | 1) => Ok(()),
        _ => Err(WorkspaceError::GitFailed {
            action: "add".to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }),
    }
}

/// Large files that the user's own index does not hold.
fn large_untracked(git: Git) -> Result<BTreeSet<RepoPath>, WorkspaceError> {
    let list = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let is_large = |path: &&[u8]| {
        let meta = fs::symlink_metadata(git.dir().join(super::git::to_path(path)));
        meta.is_ok_and(|meta| meta.is_file() && meta.len() > exact::LARGE)
    };
    let mut large: BTreeSet<RepoPath> = records(&git.bytes(&list, &[])?)
        .filter(is_large)
        .map(<[u8]>::to_vec)
        .collect();
    if !large.is_empty() {
        let tracked = Git::at(git.dir()).bytes(&["ls-files", "-z"], &[])?;
        for path in records(&tracked) {
            large.remove(path);
        }
    }
    Ok(large)
}

fn store_text(git: Git, text: &str) -> Result<String, WorkspaceError> {
    let out = git.bytes(&["hash-object", "-w", "--stdin"], text.as_bytes())?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// The entries of the private index, where nothing is unmerged any more.
fn staged_files(git: Git) -> Result<Entries, WorkspaceError> {
    let staged = git.staged()?.into_iter();
    Ok(staged
        .filter_map(|(path, entry)| Some((path, entry?)))
        .collect())
}

pub(super) fn git_path(work_tree: &Path, name: &str) -> Result<PathBuf, WorkspaceError> {
    let path = Git::at(work_tree).line(&["rev-parse", "--git-path", name])?;
    Ok(work_tree.join(path))
}

/// Git compares file times with the index's own to notice files changed right after it was
/// written, so the copy keeps that time.
pub(super) fn copy_with_time(from: &Path, to: &Path) -> io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::copy(from, to)?;
    fs::OpenOptions::new()
        .write(true)
        .open(to)?
        .set_modified(modified)
}
