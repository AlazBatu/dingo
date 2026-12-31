//! What Dingo keeps about a private session. It has real names of files, so it lies in
//! `private-vault/`, which is closed for every private session.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::files::{self, Hashes};
use super::{Error, Result};
use crate::trust::{sha256_hex, write_atomic};

const VERSION: u32 = 1;

/// How far a private session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// The copy is being made, or making it was cut off. Prepare it again.
    Preparing,
    /// The copy waits for answers of the user. No agent may see it.
    Asking,
    Ready,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    version: u32,
    session: String,
    /// The real folder, without links.
    pub folder: PathBuf,
    /// Tells the folder from another one that is put in its place.
    number: u64,
    /// The folder with the vault, in `private-vault/folders/`.
    pub vault: String,
    pub stage: Stage,
    /// The rules that the copy was made with. Another session can change those of the folder.
    pub rules: String,
    /// The real files that masking was asked to copy, as they were then.
    pub originals: Hashes,
    /// The files of the copy before an agent saw it.
    pub copy: Hashes,
    pub results: Option<ResultFolder>,
    /// Batch of new files being placed into the copy before `originals` and `copy` are updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adding: Option<AddingBatch>,
}

/// All-or-nothing journal for a batch of new files entering the copy.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AddingBatch {
    /// Unique temp file names created inside `work` for this batch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temps: Vec<String>,
    /// Parent directories that did not exist before this batch created them (relative to `work`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<String>,
    /// Rules TOML applied once the batch commits; kept out of `record.rules` until then.
    pub rules: String,
    /// Files belonging to this batch.
    pub files: Vec<AddingFile>,
    /// False while files are still being placed (recovery rolls back); true once every file has
    /// landed in `work` (recovery finishes promoting them into `originals` and `copy`).
    pub committed: bool,
}

/// A new file staged to enter the copy, kept until `originals` and `copy` are updated.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AddingFile {
    /// Its real path inside `folder`.
    pub original: String,
    /// Its SHA-256 when it was masked.
    pub original_hash: String,
    /// Its path inside the masked copy.
    pub copy: String,
    /// The SHA-256 of the masked file.
    pub copy_hash: String,
    /// Inode of the file created by this batch, recorded before moving it into place. Rollback
    /// deletes `copy` only when it still points to this exact inode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ino: Option<u64>,
}

/// The folder in `Dingo sonuçları/` that belongs to a session.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultFolder {
    pub name: String,
    /// By the name in the copy.
    pub files: BTreeMap<String, Returned>,
}

/// A file that was turned back.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Returned {
    /// The SHA-256 of the file in the copy.
    pub masked: String,
    /// Its path inside the result folder.
    pub file: String,
    /// The SHA-256 of the result. With another one the user has changed it.
    pub real: String,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("stage", &self.stage)
            .finish_non_exhaustive()
    }
}

/// The name of the folder with the vault of `folder`.
pub(super) fn vault_of(folder: &Path) -> String {
    let mut name = sha256_hex(folder.as_os_str().as_encoded_bytes());
    name.truncate(32);
    name
}

impl Record {
    pub fn new(session: &str, folder: &Path) -> Result<Self> {
        Ok(Self {
            version: VERSION,
            session: session.to_owned(),
            folder: folder.to_owned(),
            number: files::number_of(&fs::symlink_metadata(folder)?),
            vault: vault_of(folder),
            stage: Stage::Preparing,
            rules: String::new(),
            originals: Hashes::new(),
            copy: Hashes::new(),
            results: None,
            adding: None,
        })
    }

    /// The record of `session` at `path`, or nothing when there is none.
    pub fn find(path: &Path, session: &str) -> Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Error::Damaged),
        };
        // The error of the parser would repeat a name.
        let record: Self = serde_json::from_slice(&bytes).map_err(|_| Error::Damaged)?;
        let is_whole = record.version == VERSION
            && record.session == session
            && record.folder.is_absolute()
            && record.vault == vault_of(&record.folder);
        is_whole.then_some(Some(record)).ok_or(Error::Damaged)
    }

    pub fn read(path: &Path, session: &str) -> Result<Self> {
        Self::find(path, session)?.ok_or(Error::NoRecord)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        // The error would repeat a name.
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Damaged)?;
        Ok(write_atomic(path, &bytes)?)
    }

    /// Whether an agent may work in the copy. The folder has to be where it was: under another name
    /// the real files would be open.
    pub fn check_usable(&self) -> Result<()> {
        if self.stage != Stage::Ready {
            return Err(Error::NotReady);
        }
        let is_it = |meta: &fs::Metadata| meta.is_dir() && files::number_of(meta) == self.number;
        let there = fs::symlink_metadata(&self.folder);
        if !there.is_ok_and(|meta| is_it(&meta))
            || !fs::canonicalize(&self.folder).is_ok_and(|real| real == self.folder)
        {
            return Err(Error::Moved);
        }
        Ok(())
    }
}
