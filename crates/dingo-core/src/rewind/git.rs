//! Git plumbing for the rewind code: byte-exact paths, private indexes, and files as git
//! stores them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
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

/// Runs git in `dir`, optionally on a private index.
#[derive(Clone, Copy)]
pub(super) struct Git<'a> {
    dir: &'a Path,
    index: Option<&'a Path>,
}

impl<'a> Git<'a> {
    pub(super) fn at(dir: &'a Path) -> Self {
        Self { dir, index: None }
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

    fn command(&self, args: &[&str]) -> io::Result<Command> {
        let mut command = crate::workspace::git_command()?;
        command.args(args).current_dir(self.dir);
        if let Some(index) = self.index {
            command.env("GIT_INDEX_FILE", index);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    pub(super) fn output(&self, args: &[&str], stdin: &[u8]) -> io::Result<Output> {
        let mut child = self.command(args)?.spawn()?;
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

    /// Writes a tree of nothing but `entries`, using `scratch` as the index.
    pub(super) fn tree_of<'e>(
        &self,
        scratch: &Path,
        entries: impl IntoIterator<Item = (&'e RepoPath, &'e Entry)>,
    ) -> Result<String, WorkspaceError> {
        let mut entries = entries.into_iter().peekable();
        if entries.peek().is_none() {
            // `write-tree` names the empty tree without storing it, which `git fsck` reports.
            return self.line(&["hash-object", "-t", "tree", "-w", "--stdin"]);
        }
        let git = self.with_index(scratch);
        git.line(&["read-tree", "--empty"])?;
        git.update_index(entries.map(|(path, entry)| (path, Some(entry))))?;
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

    /// The entries of the index; `None` for a path with a merge conflict.
    pub(super) fn staged(&self) -> Result<BTreeMap<RepoPath, Option<Entry>>, WorkspaceError> {
        let out = self.bytes(&["ls-files", "-s", "-z"], &[])?;
        let mut staged = BTreeMap::new();
        for (meta, path) in records(&out).filter_map(|record| split_once(record, b'\t')) {
            if let [mode, oid, stage] = meta.split(' ').collect::<Vec<_>>()[..] {
                staged.insert(path, (stage == "0").then(|| entry(mode, oid)));
            }
        }
        Ok(staged)
    }

    /// Whether a boolean setting is on.
    pub(super) fn is_set(&self, setting: &str) -> bool {
        self.line(&["config", "--type=bool", setting])
            .is_ok_and(|value| value == "true")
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
        let links = Scratch::new_in(&std::env::temp_dir())?;
        let mut walk = Walk::new(self.dir);
        let mut seen = BTreeMap::new();
        let (mut hashed, mut names) = (Vec::new(), Vec::new());
        for path in paths {
            let full = self.dir.join(to_path(path));
            let meta = walk.metadata(path);
            let on_disk = match &meta {
                None => OnDisk::Missing,
                Some(meta) if meta.is_dir() => OnDisk::Dir,
                Some(meta) if meta.is_symlink() => {
                    let target = links.join(&hashed.len().to_string());
                    fs::write(&target, path_bytes(&fs::read_link(&full)?))?;
                    names.extend(quoted(&path_bytes(&target)));
                    hashed.push((path, "120000"));
                    OnDisk::Other
                }
                Some(meta) if meta.is_file() && fs::File::open(&full).is_ok() => {
                    names.extend(quoted(path));
                    hashed.push((path, file_mode(meta)));
                    OnDisk::Other
                }
                Some(_) => OnDisk::Other,
            };
            seen.insert(path.clone(), Seen { on_disk, meta });
        }
        if !hashed.is_empty() {
            let mut args = vec!["hash-object", "--no-filters", "--stdin-paths"];
            if store {
                args.push("-w");
            }
            let out = self.bytes(&args, &names)?;
            let oids = String::from_utf8_lossy(&out).into_owned();
            for ((path, mode), oid) in hashed.into_iter().zip(oids.lines()) {
                if let Some(seen) = seen.get_mut(path) {
                    seen.on_disk = OnDisk::File(entry(mode, oid));
                }
            }
        }
        Ok(seen)
    }

    /// The size of each object, `None` where there is none.
    pub(super) fn sizes<'e>(
        &self,
        entries: impl IntoIterator<Item = Option<&'e Entry>>,
    ) -> Result<Vec<Option<u64>>, WorkspaceError> {
        let oid = |entry: Option<&Entry>| entry.map_or("none", |entry| &entry.oid).to_owned();
        let asked: Vec<String> = entries.into_iter().map(oid).collect();
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let args = ["cat-file", "--batch-check=%(objectsize)"];
        let out = self.bytes(&args, (asked.join("\n") + "\n").as_bytes())?;
        let sizes = String::from_utf8_lossy(&out);
        Ok(sizes.lines().map(|size| size.parse().ok()).collect())
    }

    /// Writes each blob to its new file, byte for byte.
    pub(super) fn write_blobs(&self, blobs: &[(&str, PathBuf)]) -> Result<(), WorkspaceError> {
        if blobs.is_empty() {
            return Ok(());
        }
        let asked: String = blobs.iter().map(|(oid, _)| format!("{oid}\n")).collect();
        let mut child = self.command(&["cat-file", "--batch"])?.spawn()?;
        let broken = || io::Error::from(io::ErrorKind::BrokenPipe);
        let mut stdin = child.stdin.take().ok_or_else(broken)?;
        let stdout = child.stdout.take().ok_or_else(broken)?;
        drop(child.stderr.take());
        let copied = std::thread::scope(|scope| -> io::Result<()> {
            scope.spawn(move || drop(stdin.write_all(asked.as_bytes())));
            let mut from = io::BufReader::new(stdout);
            for (oid, to) in blobs {
                // `<oid> blob <size>`, the content, and a newline.
                let mut header = String::new();
                from.read_line(&mut header)?;
                let size = header.trim_end().rsplit_once(" blob ");
                let size = size.and_then(|(_, size)| size.parse().ok());
                let size: u64 = size.ok_or_else(|| {
                    io::Error::other(format!("git no longer has the object {oid}"))
                })?;
                let mut file = fs::File::create_new(to)?;
                if io::copy(&mut from.by_ref().take(size), &mut file)? != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                from.read_exact(&mut [0])?;
            }
            Ok(())
        });
        if copied.is_err() {
            let _ = child.kill();
        }
        child.wait()?;
        Ok(copied?)
    }
}

/// Looks at paths of a work tree without following a symlink on the way.
pub(super) struct Walk<'a> {
    root: &'a Path,
    /// Whether a directory is, or lies behind, a symlink.
    linked: HashMap<Vec<u8>, bool>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            linked: HashMap::new(),
        }
    }

    pub(super) fn metadata(&mut self, path: &[u8]) -> Option<fs::Metadata> {
        let meta = fs::symlink_metadata(self.root.join(to_path(path))).ok()?;
        (!self.is_linked(ancestors(path).next())).then_some(meta)
    }

    fn is_linked(&mut self, dir: Option<&[u8]>) -> bool {
        let Some(dir) = dir else {
            return false;
        };
        if let Some(linked) = self.linked.get(dir) {
            return *linked;
        }
        let meta = fs::symlink_metadata(self.root.join(to_path(dir)));
        let linked =
            meta.is_ok_and(|meta| meta.is_symlink()) || self.is_linked(ancestors(dir).next());
        self.linked.insert(dir.to_vec(), linked);
        linked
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
    /// Of whatever is there, directories included.
    pub meta: Option<fs::Metadata>,
}

/// Cheap evidence that a file is still the one that was looked at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp {
    pub inode: u64,
    pub modified: i64,
    /// When anything about the file changed last, its name and permissions included. Unlike
    /// `modified`, no program can set it.
    pub changed: i64,
    pub len: u64,
}

impl Stamp {
    pub(super) fn of(meta: &fs::Metadata) -> Self {
        let since_epoch = |time: SystemTime| {
            let since = time.duration_since(SystemTime::UNIX_EPOCH);
            since.map_or(0, |since| since.as_nanos() as i64)
        };
        #[cfg(unix)]
        let (inode, changed) = {
            use std::os::unix::fs::MetadataExt;
            let changed = meta.ctime().wrapping_mul(1_000_000_000);
            (meta.ino(), changed.wrapping_add(meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let (inode, changed) = (0, 0);
        Self {
            inode,
            modified: meta.modified().map_or(0, since_epoch),
            changed,
            len: meta.len(),
        }
    }

    pub(super) fn at(path: &Path) -> Option<Self> {
        fs::symlink_metadata(path).ok().as_ref().map(Self::of)
    }

    /// Whether this is the same file with the same content, moved or not. Moving a file
    /// counts as a change to it.
    pub(super) fn is_same_file(&self, other: &Self) -> bool {
        (self.inode, self.modified, self.len) == (other.inode, other.modified, other.len)
    }
}

/// A directory of its own, removed on drop.
pub(super) struct Scratch(PathBuf);

impl Scratch {
    pub(super) fn new_in(parent: &Path) -> io::Result<Self> {
        let dir = parent.join(format!("dingo-turn-{}", Uuid::new_v4()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    pub(super) fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

/// The permission bits of a file; 0 where there are none.
#[cfg(unix)]
pub(super) fn permissions(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
pub(super) fn permissions(_: &fs::Metadata) -> u32 {
    0
}

/// How git records a plain file.
fn file_mode(meta: &fs::Metadata) -> &'static str {
    match permissions(meta) & 0o100 {
        0 => "100644",
        _ => "100755",
    }
}
