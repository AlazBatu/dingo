//! Free space on the disk. A full one makes CLIs, builds and SQLite fail with errors that name
//! everything but the disk.
use std::path::Path;

/// Below this a build or a session database can fail any moment.
const LOW: u64 = 2 * 1024 * 1024 * 1024;
/// Below this nothing useful can start.
const FULL: u64 = 200 * 1024 * 1024;

/// Bytes a user may still write on the disk that holds `path`. `None` when it cannot be told.
pub fn free_bytes(path: &Path) -> Option<u64> {
    // A folder that does not exist yet will be on the disk of its parent.
    let path = path.ancestors().find(|dir| dir.exists())?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` ends with NUL, and `stat` is read only after the call filled it.
        let stat = unsafe {
            if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
                return None;
            }
            stat.assume_init()
        };
        if stat.f_flag & libc::ST_RDONLY != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0u64;
        // SAFETY: `path` ends with NUL, `free` lives through the call, and the other two may be null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Space {
    Enough,
    /// Worth a warning.
    Low(String),
    /// Too little to start.
    Full(String),
}

fn judge(free: u64) -> Space {
    let mb = free / (1024 * 1024);
    if free < FULL {
        Space::Full(format!(
            "The disk is full: only {mb} MB are free. Free some space, then send the message again."
        ))
    } else if free < LOW {
        Space::Low(format!(
            "The disk is almost full: {mb} MB are free. Builds and agents can fail with unclear errors."
        ))
    } else {
        Space::Enough
    }
}

/// The state of the fuller of the disks with `paths`.
pub fn check(paths: &[&Path]) -> Space {
    paths
        .iter()
        .filter_map(|path| free_bytes(path))
        .min()
        .map_or(Space::Enough, judge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_when_the_disk_is_low_and_refuses_when_it_is_full() {
        assert_eq!(judge(LOW), Space::Enough);
        assert!(matches!(judge(LOW - 1), Space::Low(text) if text.contains("2047 MB")));
        assert!(matches!(judge(FULL), Space::Low(_)));
        assert!(matches!(judge(FULL - 1), Space::Full(text) if text.contains("199 MB")));
    }

    #[test]
    fn reads_the_disk_of_a_folder_that_does_not_exist_yet() {
        let here = std::env::temp_dir();
        assert!(free_bytes(&here).is_some_and(|free| free > 0));
        assert!(free_bytes(&here.join("no/such/folder")).is_some());
    }
}
