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

/// Names the process and the Dingo that started it, each with its start time: a later process
/// may get the number.
fn entry(pid: u32) -> String {
    let owner = std::process::id();
    let started = crate::process::started_at;
    format!("{}\n{owner}\n{}", started(pid), started(owner))
}

/// Whether the Dingo that listed the process still runs, such as `dingo run` in a terminal.
fn has_owner(mut entry: std::str::Lines) -> bool {
    let (Some(owner), Some(started)) = (entry.next(), entry.next()) else {
        return false;
    };
    owner
        .parse()
        .is_ok_and(|owner| !started.is_empty() && crate::process::started_at(owner) == started)
}

/// Lists a process that leads its own group.
pub(crate) fn list(data_dir: &Path, pid: u32) -> Listed {
    let path = folder(data_dir).join(pid.to_string());
    let listed = cfg!(unix)
        && pid > 1
        && std::fs::create_dir_all(folder(data_dir)).is_ok()
        && std::fs::write(&path, entry(pid)).is_ok();
    Listed(listed.then_some(path))
}

/// Ends what an earlier daemon of this data directory left behind.
pub(crate) fn end_all(data_dir: &Path) {
    for file in std::fs::read_dir(folder(data_dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let text = std::fs::read_to_string(file.path()).unwrap_or_default();
        let mut lines = text.lines();
        let started = lines.next().unwrap_or_default();
        if has_owner(lines) {
            continue;
        }
        let pid = file.file_name().to_str().and_then(|name| name.parse().ok());
        if let Some(pid) = pid.filter(|pid| *pid > 1) {
            if !started.is_empty() && crate::process::started_at(pid) == started {
                crate::process::kill_process_group_immediate(pid);
            }
        }
        let _ = std::fs::remove_file(file.path());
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
        let mut owned = sleeper();
        let _owned = list(&data, owned.id());
        drop(list(&data, done.id()));
        // Daemons that were killed listed these two.
        let write = |child: &Child, started: String| {
            let text = format!("{started}\n1999999\nThu Jan  1 00:00:00 1970");
            std::fs::write(folder(&data).join(child.id().to_string()), text).unwrap();
        };
        write(&left, crate::process::started_at(left.id()));
        write(&reused, "another time".to_owned());

        end_all(&data);
        assert!(!left.wait().unwrap().success());
        assert!(done.try_wait().unwrap().is_none());
        assert!(reused.try_wait().unwrap().is_none());
        assert!(owned.try_wait().unwrap().is_none(), "its Dingo still runs");
        assert_eq!(std::fs::read_dir(folder(&data)).unwrap().count(), 1);

        for child in [&mut done, &mut reused, &mut owned] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        std::fs::remove_dir_all(&data).unwrap();
    }
}
