//! Git plumbing for the rewind code: byte-exact paths, private indexes, and files as git
//! stores them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::SystemTime;

use uuid::Uuid;

use crate::workspace::WorkspaceError;

/// A path relative to the work tree, as git prints it with `-z`.
pub(super) type RepoPath = Vec<u8>;

/// A tree or index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub mode: String,
    pub oid: String,
}

pub(super) type Entries = BTreeMap<RepoPath, Entry>;

/// Mode of a submodule or nested repository.
pub(super) const GITLINK: &str = "160000";

/// Runs git in `dir`, optionally on a private index or with a separate git directory.
#[derive(Clone, Copy)]
pub(super) struct Git<'a> {
    dir: &'a Path,
    index: Option<&'a Path>,
    git_dir: Option<&'a Path>,
}

impl<'a> Git<'a> {
    pub(super) fn at(dir: &'a Path) -> Self {
        Self {
            dir,
            index: None,
            git_dir: None,
        }
    }

    /// Uses `dir` as the work tree of the repository in `git_dir`.
    pub(super) fn detached(dir: &'a Path, git_dir: &'a Path) -> Self {
        Self {
            dir,
            index: None,
            git_dir: Some(git_dir),
        }
    }

    pub(super) fn with_index(self, index: &'a Path) -> Self {
        Self {
            index: Some(index),
            ..self
        }
    }

    pub(super) fn dir(&self) -> &'a Path {
        self.dir
    }

    pub(super) fn output(&self, args: &[&str], stdin: &[u8]) -> io::Result<Output> {
        let mut command = Command::new("git");
        command.args(args).current_dir(self.dir);
        if let Some(index) = self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        if let Some(git_dir) = self.git_dir {
            command
                .env("GIT_DIR", git_dir)
                .env("GIT_WORK_TREE", self.dir);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut pipe = child.stdin.take();
        std::thread::scope(|scope| {
            // On its own thread: git may fill its output pipe before it has read everything.
            scope.spawn(move || {
                // A git that stops early reports that through its exit code.
                let _ = pipe.as_mut().map(|pipe| pipe.write_all(stdin));
            });
            child.wait_with_output()
        })
    }

    pub(super) fn bytes(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, WorkspaceError> {
        let output = self.output(args, stdin)?;
        if !output.status.success() {
            return Err(WorkspaceError::GitFailed {
                action: args.join(" "),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(output.stdout)
    }

    pub(super) fn line(&self, args: &[&str]) -> Result<String, WorkspaceError> {
        let out = self.bytes(args, &[])?;
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    }

    pub(super) fn lines(&self, args: &[&str]) -> Result<BTreeSet<String>, WorkspaceError> {
        Ok(self.line(args)?.lines().map(str::to_owned).collect())
    }

    /// The files of a tree or commit.
    pub(super) fn tree(&self, tree: &str) -> Result<Entries, WorkspaceError> {
        let out = self.bytes(&["ls-tree", "-r", "-z", "--full-tree", tree], &[])?;
        Ok(records(&out)
            .filter_map(|record| {
                let (meta, path) = split_once(record, b'\t')?;
                let mut fields = meta.split(' ');
                let (mode, _kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
                Some((path, entry(mode, oid)))
            })
            .collect())
    }

    /// Writes `entries` on top of the tree `base` as a new tree, using `scratch` as the index.
    pub(super) fn write_tree<'e>(
        &self,
        scratch: &Path,
        base: &str,
        entries: impl IntoIterator<Item = (&'e RepoPath, Option<&'e Entry>)>,
    ) -> Result<String, WorkspaceError> {
        let git = self.with_index(scratch);
        git.line(&["read-tree", base])?;
        git.update_index(entries)?;
        git.line(&["write-tree"])
    }

    /// Sets index entries, or removes those that are `None`.
    pub(super) fn update_index<'e>(
        &self,
        entries: impl IntoIterator<Item = (&'e RepoPath, Option<&'e Entry>)>,
    ) -> Result<(), WorkspaceError> {
        let (mut removed, mut set) = (Vec::new(), Vec::new());
        for (path, entry) in entries {
            if let Some(Entry { mode, oid }) = entry {
                set.extend_from_slice(format!("{mode} {oid}\t").as_bytes());
                set.extend_from_slice(path);
                set.push(0);
            } else {
                removed.extend_from_slice(path);
                removed.push(0);
            }
        }
        // Removals go first: a file may take the place of a directory.
        self.bytes(
            &["update-index", "--force-remove", "-z", "--stdin"],
            &removed,
        )?;
        self.bytes(&["update-index", "-z", "--index-info"], &set)?;
        Ok(())
    }

    pub(super) fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
    ) -> Result<String, WorkspaceError> {
        let mut args = vec!["-c", "user.name=dingo", "-c", "user.email=dingo@local"];
        args.extend(["commit-tree", tree, "-m", message]);
        for parent in parents {
            args.extend(["-p", parent]);
        }
        self.line(&args)
    }

    pub(super) fn head(&self) -> Result<String, WorkspaceError> {
        self.line(&["rev-parse", "--verify", "HEAD"])
    }

    /// The branch ref `HEAD` points at, or `HEAD` when it is detached.
    pub(super) fn head_ref(&self) -> String {
        self.line(&["symbolic-ref", "--quiet", "HEAD"])
            .unwrap_or_else(|_| "HEAD".to_owned())
    }

    /// Looks at `paths` in this work tree without following a symlink on the way. `store`
    /// also writes the content of the files into the object database.
    pub(super) fn look<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p RepoPath>,
        store: bool,
    ) -> Result<BTreeMap<RepoPath, Seen>, WorkspaceError> {
        let mut hash = vec!["hash-object", "--no-filters"];
        if store {
            hash.push("-w");
        }
        let mut seen = BTreeMap::new();
        let mut plain_files = Vec::new();
        let mut names = Vec::new();
        for path in paths {
            let full = self.dir.join(to_path(path));
            let meta = match fs::symlink_metadata(&full) {
                Ok(_) if self.is_behind_a_symlink(path) => None,
                Ok(meta) => Some(meta),
                Err(_) => None,
            };
            let on_disk = match &meta {
                None => OnDisk::Missing,
                Some(meta) if meta.is_dir() => OnDisk::Dir,
                Some(meta) if meta.is_symlink() => {
                    let target = path_bytes(&fs::read_link(&full)?);
                    let mut args = hash.clone();
                    args.push("--stdin");
                    let oid = String::from_utf8_lossy(&self.bytes(&args, &target)?)
                        .trim()
                        .to_owned();
                    OnDisk::File(entry("120000", &oid))
                }
                Some(meta) if meta.is_file() && fs::File::open(&full).is_ok() => {
                    plain_files.push((
                        path,
                        if is_executable(meta) {
                            "100755"
                        } else {
                            "100644"
                        },
                    ));
                    names.extend(quoted(path));
                    OnDisk::Other
                }
                Some(_) => OnDisk::Other,
            };
            let stamp = meta.as_ref().map(Stamp::of);
            seen.insert(path.clone(), Seen { on_disk, stamp });
        }
        if !plain_files.is_empty() {
            hash.push("--stdin-paths");
            let out = self.bytes(&hash, &names)?;
            let oids = String::from_utf8_lossy(&out).into_owned();
            for ((path, mode), oid) in plain_files.into_iter().zip(oids.lines()) {
                if let Some(seen) = seen.get_mut(path) {
                    seen.on_disk = OnDisk::File(entry(mode, oid));
                }
            }
        }
        Ok(seen)
    }

    fn is_behind_a_symlink(&self, path: &RepoPath) -> bool {
        ancestors(path).any(|dir| {
            fs::symlink_metadata(self.dir.join(to_path(dir))).is_ok_and(|meta| meta.is_symlink())
        })
    }
}

/// What a path holds on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OnDisk {
    Missing,
    Dir,
    /// A file or symlink; the entry describes its exact bytes, before any git filter.
    File(Entry),
    /// Something git cannot store, or a file that cannot be read.
    Other,
}

#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub on_disk: OnDisk,
    pub stamp: Option<Stamp>,
}

/// Cheap evidence that a file is still the one that was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    pub(super) fn of(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

/// A directory of its own, removed on drop.
pub(super) struct Scratch(PathBuf);

impl Scratch {
    pub(super) fn new_in(parent: &Path) -> io::Result<Self> {
        let dir = parent.join(format!("dingo-undo-{}", Uuid::new_v4()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    pub(super) fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Leaves the directory on disk.
    pub(super) fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

pub(super) fn entry(mode: &str, oid: &str) -> Entry {
    Entry {
        mode: mode.to_owned(),
        oid: oid.to_owned(),
    }
}

/// The NUL-terminated records of `-z` output.
pub(super) fn records(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
}

pub(super) fn split_once(record: &[u8], separator: u8) -> Option<(&str, RepoPath)> {
    let at = record.iter().position(|byte| *byte == separator)?;
    let meta = std::str::from_utf8(&record[..at]).ok()?;
    Some((meta, record[at + 1..].to_vec()))
}

/// The directories above `path`, nearest first.
pub(super) fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let slashes = path.iter().enumerate().rev();
    slashes
        .filter(|(_, byte)| **byte == b'/')
        .map(|(at, _)| &path[..at])
}

pub(super) fn to_path(path: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(path))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(path).into_owned())
    }
}

/// `path` with `/` separators, as git spells it.
pub(super) fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

/// `path` as one input line git reads back byte for byte, a newline in the name included.
fn quoted(path: &[u8]) -> Vec<u8> {
    let mut line = vec![b'"'];
    for byte in path {
        match byte {
            b'"' | b'\\' => line.extend([b'\\', *byte]),
            b'\n' => line.extend(b"\\n"),
            _ => line.push(*byte),
        }
    }
    line.extend(b"\"\n");
    line
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}
