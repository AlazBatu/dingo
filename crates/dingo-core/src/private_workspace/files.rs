//! Files and folders of private sessions. Nothing here follows a link.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::{Error, Result};
use crate::trust::sha256_hex;

/// Files by their path inside a folder, with `/` between its parts, and the SHA-256 of each.
pub(super) type Hashes = BTreeMap<String, String>;

/// Something in a folder that is no folder to look into.
pub(super) struct Entry {
    /// The path inside the folder, with `/` between its parts.
    pub name: String,
    pub path: PathBuf,
    /// Whether it is a file. Links, hidden folders and names that are no text are not.
    pub is_file: bool,
}

/// Everything below `folder` but `without`, in the order of the names. A hidden folder is one entry.
pub(super) fn walk(folder: &Path, without: Option<&Path>) -> io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    add(folder, "", without, &mut found)?;
    Ok(found)
}

fn add(
    folder: &Path,
    before: &str,
    without: Option<&Path>,
    found: &mut Vec<Entry>,
) -> io::Result<()> {
    let mut entries = fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if without.is_some_and(|without| is_same(&path, without)) {
            continue;
        }
        let file_name = entry.file_name();
        let is_text = file_name.to_str().is_some();
        let name = format!("{before}{}", file_name.to_string_lossy());
        let kind = entry.file_type()?;
        let is_hidden = file_name.to_string_lossy().starts_with(['.', '~']);
        if kind.is_dir() && is_text && !is_hidden {
            add(&path, &format!("{name}/"), None, found)?;
        } else {
            found.push(Entry {
                name,
                path,
                is_file: kind.is_file() && is_text,
            });
        }
    }
    Ok(())
}

pub(super) fn hash(file: &Path) -> io::Result<String> {
    Ok(sha256_hex(&fs::read(file)?))
}

/// The number that the volume has for a folder. It stays when the folder is renamed, and another
/// folder in its place has another one.
#[cfg(unix)]
pub(super) fn number_of(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

// No private session starts there.
#[cfg(not(unix))]
pub(super) fn number_of(_meta: &fs::Metadata) -> u64 {
    0
}

/// Whether both paths are the same file or folder, however they are written.
#[cfg(unix)]
fn is_same(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |path| fs::symlink_metadata(path).map(|meta| (meta.dev(), meta.ino()));
    matches!((id(one), id(other)), (Ok(one), Ok(other)) if one == other)
}

#[cfg(not(unix))]
fn is_same(one: &Path, other: &Path) -> bool {
    one == other
}

/// The path of `path` inside `folder`, empty for the folder itself. Both without links.
pub(super) fn inside(path: &Path, folder: &Path) -> Option<PathBuf> {
    let around = path
        .ancestors()
        .find(|around| *around == folder || is_same(around, folder))?;
    path.strip_prefix(around).ok().map(Path::to_owned)
}

/// The path without links, also when its last parts do not exist. An error when nobody can say
/// where it leads.
pub(crate) fn resolve(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let mut missing = Vec::new();
    for there in path.ancestors() {
        match fs::canonicalize(there) {
            Ok(mut real) => {
                real.extend(missing.iter().rev());
                return Ok(real);
            }
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
            // A link to something that is not there.
            Err(err) if there.is_symlink() => return Err(err),
            Err(err) => missing.push(there.file_name().ok_or(err)?),
        }
    }
    Ok(path)
}

/// Whether `path` lies in `folder` or a link on its way leads there, for a path that
/// [`resolve`] cannot follow to its end.
pub(super) fn leads_into(path: &Path, folder: &Path) -> bool {
    // As many links as the system follows. More are a circle, and that has no end anywhere.
    const LINKS: usize = 32;
    let real = resolve(folder).unwrap_or_else(|_| folder.to_owned());
    let mut next = std::path::absolute(path).ok();
    for _ in 0..LINKS {
        let Some(path) = next.take() else {
            return false;
        };
        if path.starts_with(folder) {
            return true;
        }
        for there in path.ancestors() {
            if let Ok(end) = fs::canonicalize(there) {
                if inside(&end, &real).is_some() {
                    return true;
                }
                break;
            }
            if let (Ok(to), Some(beside)) = (fs::read_link(there), there.parent()) {
                let rest = path.strip_prefix(there).unwrap_or(Path::new(""));
                next = Some(beside.join(to).join(rest));
                break;
            }
        }
    }
    false
}

/// Whether `path` itself is a folder, and no link to one.
pub(super) fn is_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

pub(super) fn is_there(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Makes `folder`, readable for this user only, also when it was there with other rights. Refuses
/// a link in its place.
pub(super) fn private_folder(folder: &Path) -> Result<()> {
    if is_there(folder) && !is_folder(folder) {
        return Err(Error::Place);
    }
    fs::create_dir_all(folder)?;
    Ok(set_mode(folder, 0o700)?)
}

/// Copies a file for this user only. Neither the lock of the Finder nor the rights come along, so
/// that the copy can be deleted.
pub(super) fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    // On the same volume of a Mac this takes no space.
    fs::copy(from, to)?;
    take_flags(to)?;
    set_mode(to, 0o600)
}

/// Writes `from` to `to` without deleting or overwriting anything. `temp` must not exist yet and
/// is created exclusively in the same folder as `work`. If the final move fails, `temp` is removed.
pub(super) fn publish_no_replace(from: &Path, temp: &Path, to: &Path) -> io::Result<()> {
    let mut file = fs::File::create_new(temp)?;
    let copied = io::copy(&mut fs::File::open(from)?, &mut file).and_then(|_| file.sync_all());
    drop(file);
    if let Err(err) = copied {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    if let Err(err) = move_no_replace(temp, to) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    Ok(())
}

/// Moves `from` to `to` atomically, refusing to replace anything at `to`.
#[cfg(target_os = "macos")]
pub(super) fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL-terminated and live through the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Moves `from` to `to` atomically, refusing to replace anything at `to`.
#[cfg(target_os = "linux")]
pub(super) fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL-terminated and live through the call.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Moves `from` to `to` without replacing anything at `to`.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

/// Puts a link that leads nowhere at `to`. Masking names links as left out and never reads them.
#[cfg(unix)]
pub(super) fn stand_in(to: &Path) -> io::Result<()> {
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    std::os::unix::fs::symlink(".", to)
}

#[cfg(not(unix))]
pub(super) fn stand_in(_to: &Path) -> io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

/// Deletes `path` and everything below it, also what an agent has write-protected. A link is
/// deleted itself, never what it leads to. A file with a second name can be one from outside, so no
/// file gets other rights, and one that is locked under several names is an error.
pub(super) fn remove(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.is_dir() {
        return fs::remove_file(path);
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    unlock(path)?;
    fs::remove_dir_all(path)
}

/// Makes the folders below `folder` writable, which is all that deleting their files needs, and
/// takes the lock of the Finder from files with this one name.
fn unlock(folder: &Path) -> io::Result<()> {
    take_flags(folder)?;
    set_mode(folder, 0o700)?;
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            unlock(&path)?;
        } else if meta.is_file() && has_one_name(&meta) {
            take_flags(&path)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn has_one_name(meta: &fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) == 1
}

#[cfg(not(unix))]
fn has_one_name(_meta: &fs::Metadata) -> bool {
    false
}

/// Takes the lock of the Finder away. `path` is no link.
#[cfg(target_os = "macos")]
fn take_flags(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `name` ends with a zero and lives through the call.
    if unsafe { libc::chflags(name.as_ptr(), 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn take_flags(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Sets the rights. `path` is no link.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}
