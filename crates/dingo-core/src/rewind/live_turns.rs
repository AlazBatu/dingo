//! Which turns are writing in a work tree right now.
//!
//! Runs that own a Dingo worktree take turns, but in the user's own checkout several sessions
//! may work at once, and then nothing tells whose change is whose. Each turn signs in here,
//! and learns at its end whether it was alone.
//!
//! A turn is a file its process holds a lock on, so the operating system ends the turn when
//! the process dies. A second file next to it says that the turn was not alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::process::{lock_file_exclusive, try_lock_file_exclusive};

const LOCK: &str = "dingo-turns";
const DIR: &str = "dingo-live-turns";
const SHARED: &str = "shared";

/// The turns under way. Nobody can sign in or out while this is held.
pub(super) struct LiveTurns {
    dir: PathBuf,
    _lock: fs::File,
}

fn open_lock(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

impl LiveTurns {
    /// Opens the lock in `git_dir`, unlocked: lock the file before [`Self::locked`].
    pub(super) fn open(git_dir: &Path) -> io::Result<fs::File> {
        open_lock(&git_dir.join(LOCK))
    }

    pub(super) fn locked(git_dir: &Path, lock: fs::File) -> Self {
        Self {
            dir: git_dir.join(DIR),
            _lock: lock,
        }
    }

    pub(super) fn lock(git_dir: &Path) -> io::Result<Self> {
        let file = Self::open(git_dir)?;
        lock_file_exclusive(&file)?;
        Ok(Self::locked(git_dir, file))
    }

    /// Tells every turn under way that someone else changed files meanwhile.
    pub(super) fn mark_shared(&self) -> io::Result<()> {
        for turn in self.turns()? {
            fs::write(turn.with_extension(SHARED), "")?;
        }
        Ok(())
    }

    /// The turns whose process is alive. The files of the others are deleted.
    fn turns(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut turns = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some() {
                continue;
            }
            if try_lock_file_exclusive(&open_lock(&path)?)? {
                let _ = fs::remove_file(path.with_extension(SHARED));
                let _ = fs::remove_file(&path);
            } else {
                turns.push(path);
            }
        }
        Ok(turns)
    }
}

/// One turn's place in the list, given up on drop.
pub(super) struct LiveTurn {
    git_dir: PathBuf,
    path: PathBuf,
    /// Open and locked for as long as the turn runs.
    file: Option<fs::File>,
}

impl LiveTurn {
    pub(super) fn sign_in(git_dir: &Path) -> io::Result<Self> {
        let live = LiveTurns::lock(git_dir)?;
        fs::create_dir_all(&live.dir)?;
        let path = live.dir.join(Uuid::new_v4().to_string());
        let file = open_lock(&path)?;
        lock_file_exclusive(&file)?;
        let turn = Self {
            git_dir: git_dir.to_path_buf(),
            path,
            file: Some(file),
        };
        if live.turns()?.len() > 1 {
            live.mark_shared()?;
        }
        Ok(turn)
    }

    /// Whether anyone else signed in while this turn ran. A lost record counts as yes.
    pub(super) fn was_shared(&self) -> bool {
        LiveTurns::lock(&self.git_dir).is_err()
            || !self.path.exists()
            || self.path.with_extension(SHARED).exists()
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let _live = LiveTurns::lock(&self.git_dir);
        drop(self.file.take());
        let _ = fs::remove_file(self.path.with_extension(SHARED));
        let _ = fs::remove_file(&self.path);
    }
}
