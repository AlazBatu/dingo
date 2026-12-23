//! The exact bytes of the files in a work tree.
//!
//! Git's own record is not enough to put a file back. Filters, line-ending rules, and
//! encodings change content on its way into git, and the way back need not lead to the same
//! bytes. So every file is also stored as it is on disk. Hashing a whole work tree takes a
//! while, so the results are remembered next to the git index and used again for files whose
//! [`Stamp`] is unchanged, which is also how git tells.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use uuid::Uuid;

use super::git::{
    entry, permissions, records, split_once, Entries, Entry, Git, OnDisk, RepoPath, Stamp, Walk,
};
use crate::workspace::WorkspaceError;

/// A larger file is stored only if git holds its content already.
pub(super) const LARGE: u64 = 50 * 1024 * 1024;

/// How often a file that changes while it is read is read again.
const ATTEMPTS: usize = 3;

/// What a file holds, if Dingo has a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Content {
    /// The entry describes the exact bytes on disk.
    Kept(Entry),
    TooLarge,
    /// No permission, not a plain file, or it kept changing.
    Unreadable,
}

/// A file as a turn found or left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Held {
    pub content: Content,
    /// Its permission bits.
    pub mode: u32,
}

impl Held {
    /// The copy, if there is one.
    pub(super) fn kept(&self) -> Option<&Entry> {
        match &self.content {
            Content::Kept(entry) => Some(entry),
            Content::TooLarge | Content::Unreadable => None,
        }
    }
}

/// The files of a work tree at one moment.
pub(super) type Files = BTreeMap<RepoPath, (Held, Stamp)>;

/// Records the files that are at `paths` now. `staged` is what the index of `git` holds.
pub(super) fn files<'p>(
    git: Git,
    git_dir: &Path,
    staged: &Entries,
    paths: impl IntoIterator<Item = &'p RepoPath>,
) -> Result<Files, WorkspaceError> {
    let mut known = Known::open(git_dir)?;
    let mut files = Files::new();
    let mut pending: Vec<&RepoPath> = paths.into_iter().collect();
    for attempt in 1..=ATTEMPTS {
        let mut walk = Walk::new(git.dir());
        let (mut unknown, mut large) = (Vec::new(), Vec::new());
        for path in std::mem::take(&mut pending) {
            let Some(meta) = walk.metadata(path).filter(|meta| !meta.is_dir()) else {
                continue;
            };
            let (mode, stamp) = (permissions(&meta), Stamp::of(&meta));
            if let Some(entry) = known.content(path, &stamp) {
                let content = Content::Kept(entry);
                files.insert(path.clone(), (Held { content, mode }, stamp));
            } else if stamp.len > LARGE {
                large.push((path, mode, stamp));
            } else {
                unknown.push(path);
            }
        }
        // Git may hold a large file as it is. The size rules most others out without reading
        // them, for example those behind a Git LFS pointer. The rest are compared below.
        let sizes = git.sizes(large.iter().map(|(path, ..)| staged.get(*path)))?;
        for ((path, mode, stamp), size) in large.into_iter().zip(sizes) {
            if size == Some(stamp.len) {
                unknown.push(path);
            } else {
                let content = Content::TooLarge;
                files.insert(path.clone(), (Held { content, mode }, stamp));
            }
        }
        let seen = match git.look(unknown.iter().copied(), true) {
            Ok(seen) => seen,
            // A file may have gone away before git read it.
            Err(_) if attempt < ATTEMPTS => {
                pending = unknown;
                continue;
            }
            Err(err) => return Err(err),
        };
        for path in unknown {
            let seen = &seen[path];
            let Some(meta) = &seen.meta else {
                continue;
            };
            let stamp = Stamp::of(meta);
            let mut content = match &seen.on_disk {
                OnDisk::Missing | OnDisk::Dir => continue,
                OnDisk::File(entry) => Content::Kept(entry.clone()),
                OnDisk::Other => Content::Unreadable,
            };
            if walk.metadata(path).as_ref().map(Stamp::of).as_ref() != Some(&stamp) {
                if attempt < ATTEMPTS {
                    pending.push(path);
                    continue;
                }
                content = Content::Unreadable;
            }
            if let Content::Kept(entry) = &content {
                known.remember(path, &stamp, entry);
            }
            let mode = permissions(meta);
            files.insert(path.clone(), (Held { content, mode }, stamp));
        }
        if pending.is_empty() {
            break;
        }
    }
    known.save(&files)?;
    Ok(files)
}

/// Forgets every remembered hash. Git may have deleted an object nothing refers to any more.
pub(super) fn forget(git_dir: &Path) -> io::Result<()> {
    match fs::remove_file(git_dir.join(FILE_NAME)) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

const FILE_NAME: &str = "dingo-files";
const HEADER: &str = "dingo files 1";

/// A file this young may change once more without getting a new time.
const SETTLED: Duration = Duration::from_secs(2);

/// Hashes of files looked at earlier.
struct Known {
    path: PathBuf,
    /// Takes the place of `path` when there is something new.
    next: PathBuf,
    entries: HashMap<RepoPath, (Stamp, Entry)>,
    /// Files changed after this moment are not settled, by the clock of the file system.
    settled: i64,
    changed: bool,
}

impl Known {
    fn open(git_dir: &Path) -> io::Result<Self> {
        let path = git_dir.join(FILE_NAME);
        let next = git_dir.join(format!("{FILE_NAME}-{}", Uuid::new_v4()));
        let created = Stamp::of(&fs::File::create_new(&next)?.metadata()?).modified;
        let text = fs::read(&path).unwrap_or_default();
        let mut lines = records(&text);
        let mut entries = HashMap::new();
        if lines.next() == Some(HEADER.as_bytes()) {
            entries.extend(lines.filter_map(parse));
        }
        Ok(Self {
            path,
            next,
            entries,
            settled: created - SETTLED.as_nanos() as i64,
            changed: false,
        })
    }

    fn content(&self, path: &RepoPath, stamp: &Stamp) -> Option<Entry> {
        let (known, entry) = self.entries.get(path)?;
        (known == stamp).then(|| entry.clone())
    }

    fn remember(&mut self, path: &RepoPath, stamp: &Stamp, entry: &Entry) {
        self.changed = true;
        if stamp.modified.max(stamp.changed) < self.settled {
            let known = (stamp.clone(), entry.clone());
            self.entries.insert(path.clone(), known);
        } else {
            self.entries.remove(path);
        }
    }

    /// Remembers the hashes of `files` for the next time.
    fn save(&self, files: &Files) -> io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        let mut out = io::BufWriter::new(fs::File::create(&self.next)?);
        write!(out, "{HEADER}\0")?;
        let entries = self.entries.iter();
        for (path, (stamp, Entry { mode, oid })) in entries.filter(|(p, _)| files.contains_key(*p))
        {
            let Stamp {
                inode,
                modified,
                changed,
                len,
            } = stamp;
            write!(out, "{mode} {oid} {inode} {modified} {changed} {len}\t")?;
            out.write_all(path)?;
            out.write_all(&[0])?;
        }
        out.into_inner().map_err(|err| err.into_error())?;
        fs::rename(&self.next, &self.path)
    }
}

impl Drop for Known {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.next);
    }
}

fn parse(record: &[u8]) -> Option<(RepoPath, (Stamp, Entry))> {
    let (meta, path) = split_once(record, b'\t')?;
    let mut fields = meta.split(' ');
    let entry = entry(fields.next()?, fields.next()?);
    let stamp = Stamp {
        inode: fields.next()?.parse().ok()?,
        modified: fields.next()?.parse().ok()?,
        changed: fields.next()?.parse().ok()?,
        len: fields.next()?.parse().ok()?,
    };
    Some((path, (stamp, entry)))
}
