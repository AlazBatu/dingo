//! CLIs that outlive a Dingo that was killed. On Windows they end with it. Elsewhere they go on
//! working in a session that Dingo shows as stopped, next to the one that takes its place.
use std::path::{Path, PathBuf};

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("running")
}

/// Keeps the process in the list until it is dropped.
pub(crate) struct Listed(Option<PathBuf>);

impl Drop for Listed {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Lists a process that leads its own group.
pub(crate) fn list(data_dir: &Path, pid: u32) -> Listed {
    let path = folder(data_dir).join(pid.to_string());
    let listed = cfg!(unix)
        && pid > 1
        && std::fs::create_dir_all(folder(data_dir)).is_ok()
        && std::fs::write(&path, crate::process::started_at(pid)).is_ok();
    Listed(listed.then_some(path))
}

/// Ends what an earlier daemon of this data directory left behind. Call it only when no other
/// daemon runs.
pub(crate) fn end_all(data_dir: &Path) {
    for entry in std::fs::read_dir(folder(data_dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let started = std::fs::read_to_string(entry.path()).unwrap_or_default();
        if let Some(pid) = pid.filter(|pid| *pid > 1) {
            // A later process may have got the number.
            if !started.is_empty() && crate::process::started_at(pid) == started {
                crate::process::kill_process_group_immediate(pid);
            }
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    fn sleeper() -> Child {
        Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap()
    }

    #[test]
    fn ends_what_was_left_behind_and_nothing_else() {
        let data = std::env::temp_dir().join(format!("dingo-orphans-{}", uuid::Uuid::new_v4()));
        let (mut left, mut done, mut reused) = (sleeper(), sleeper(), sleeper());
        // The daemon that listed it was killed, so nothing dropped the entry.
        std::mem::forget(list(&data, left.id()));
        drop(list(&data, done.id()));
        std::fs::write(folder(&data).join(reused.id().to_string()), "another time").unwrap();

        end_all(&data);
        assert!(!left.wait().unwrap().success());
        assert!(done.try_wait().unwrap().is_none());
        assert!(reused.try_wait().unwrap().is_none());
        assert_eq!(std::fs::read_dir(folder(&data)).unwrap().count(), 0);

        for child in [&mut done, &mut reused] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        std::fs::remove_dir_all(&data).unwrap();
    }
}
