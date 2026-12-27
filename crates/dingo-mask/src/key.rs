//! The key of a vault, and where it is kept.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ring::rand::{SecureRandom as _, SystemRandom};

use crate::key_store;
use crate::{Error, Result};

const KEY_BYTES: usize = 32;

/// An AES-256 key. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; KEY_BYTES]);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(hidden)")
    }
}

impl Key {
    pub fn random() -> Result<Self> {
        Ok(Self(random_bytes()?))
    }

    /// Reads 64 hex digits.
    pub fn from_hex(text: &str) -> Result<Self> {
        from_hex(text.trim())
            .and_then(|bytes| bytes.try_into().ok())
            .map(Self)
            .ok_or(Error::Key("it is not 64 hex digits"))
    }

    pub(crate) fn to_hex(&self) -> String {
        to_hex(&self.0)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Where the key of a vault comes from.
#[derive(Debug, Clone)]
pub enum KeySource {
    /// The key store of the system, under the id of the vault.
    System,
    /// A file with 64 hex digits that the user made. This program only reads it.
    File(PathBuf),
    /// A key that the caller holds.
    Given(Key),
}

impl KeySource {
    pub(crate) fn file(&self) -> Option<PathBuf> {
        match self {
            Self::File(path) => Some(path.clone()),
            Self::System | Self::Given(_) => None,
        }
    }

    pub(crate) fn load(&self, vault: &Path, id: &str) -> Result<Key> {
        match self {
            Self::System => Key::from_hex(&key_store::read(id)?),
            Self::File(path) => read_file(path, vault),
            Self::Given(key) => Ok(key.clone()),
        }
    }

    /// The key for a new vault.
    pub(crate) fn create(&self, vault: &Path, id: &str) -> Result<Key> {
        match self {
            Self::System => {
                let key = Key::random()?;
                key_store::write(id, &key.to_hex(), vault)?;
                Ok(key)
            }
            Self::File(_) | Self::Given(_) => self.load(vault, id),
        }
    }

    /// Takes back what [`KeySource::create`] stored.
    pub(crate) fn discard(&self, id: &str) {
        if matches!(self, Self::System) {
            let _ = key_store::delete(id);
        }
    }
}

fn read_file(path: &Path, vault: &Path) -> Result<Key> {
    let folder = |path: &Path| fs::canonicalize(path).ok()?.parent().map(Path::to_owned);
    let key_folder = folder(path).ok_or(Error::Key("the key file cannot be read"))?;
    let vault_folder = vault.parent().and_then(|dir| fs::canonicalize(dir).ok());
    if vault_folder.is_some_and(|vault| vault == key_folder) {
        return Err(Error::Key(
            "the key file is in the same folder as the vault; move it elsewhere",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(Error::Key(
                "other users can read the key file; run chmod 600 on it",
            ));
        }
    }
    let text = fs::read_to_string(path).map_err(|_| Error::Key("the key file cannot be read"))?;
    Key::from_hex(&text)
}

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Key("the system gave no random numbers"))?;
    Ok(bytes)
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}
