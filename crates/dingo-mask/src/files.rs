//! Writing files so that a stop in the middle leaves the old one.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use crate::Result;

/// Creates `dir` for this user only. A folder that exists keeps its rights.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    Ok(builder.create(dir)?)
}

/// Puts `bytes` at `path` in one step, readable for this user only. The caller makes sure that no
/// other process writes the same path at the same time.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".new");
    let new = path.with_file_name(name);
    let written = write_new(&new, bytes).and_then(|()| Ok(fs::rename(&new, path)?));
    if written.is_err() {
        let _ = fs::remove_file(&new);
        return written;
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn write_new(new: &Path, bytes: &[u8]) -> Result<()> {
    // One that a stopped run left. Made anew, so that its rights and a link in its place do not
    // count.
    let _ = fs::remove_file(new);
    let mut file = private_file().create_new(true).open(new)?;
    file.write_all(bytes)?;
    Ok(file.sync_all()?)
}

/// Options that write a file which only this user can read.
pub fn private_file() -> OpenOptions {
    let mut options = File::options();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}
