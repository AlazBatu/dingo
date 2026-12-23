//! Which turns are writing in a work tree right now.
//!
//! Runs that own a Dingo worktree take turns, but in the user's own checkout several sessions
//! may work at once, and then nothing tells whose change is whose. Each turn signs in here,
//! and learns at its end whether it was alone.

use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::process::{is_process_alive, lock_file_exclusive};

const FILE_NAME: &str = "dingo-turns";

/// The locked list of turns under way. Nobody can sign in or out while it is held.
pub(super) struct LiveTurns(fs::File);

struct Row {
    id: String,
    pid: u32,
    shared: bool,
}

impl LiveTurns {
    /// Opens the list in `git_dir`, unlocked: take a lock on the file before [`Self::locked`].
    pub(super) fn open(git_dir: &Path) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(git_dir.join(FILE_NAME))
    }

    pub(super) fn locked(file: fs::File) -> Self {
        Self(file)
    }

    fn lock(git_dir: &Path) -> io::Result<Self> {
        let file = Self::open(git_dir)?;
        lock_file_exclusive(&file)?;
        Ok(Self(file))
    }

    /// Tells every turn under way that someone else changed files meanwhile.
    pub(super) fn mark_shared(&mut self) -> io::Result<()> {
        let mut rows = self.rows()?;
        rows.iter_mut().for_each(|row| row.shared = true);
        self.write(&rows)
    }

    /// The turns whose process is alive.
    fn rows(&mut self) -> io::Result<Vec<Row>> {
        let mut text = String::new();
        self.0.rewind()?;
        self.0.read_to_string(&mut text)?;
        let parse = |line: &str| {
            let mut fields = line.split(' ');
            Some(Row {
                id: fields.next()?.to_owned(),
                pid: fields.next()?.parse().ok()?,
                shared: fields.next()? == "shared",
            })
        };
        let rows = text.lines().filter_map(parse);
        Ok(rows.filter(|row| is_process_alive(row.pid)).collect())
    }

    fn write(&mut self, rows: &[Row]) -> io::Result<()> {
        let mut text = String::new();
        for row in rows {
            let shared = if row.shared { "shared" } else { "alone" };
            text.push_str(&format!("{} {} {shared}\n", row.id, row.pid));
        }
        self.0.rewind()?;
        self.0.set_len(0)?;
        self.0.write_all(text.as_bytes())
    }
}

/// One turn's place in the list, given up on drop.
pub(super) struct LiveTurn {
    git_dir: PathBuf,
    id: String,
}

impl LiveTurn {
    pub(super) fn sign_in(git_dir: &Path) -> io::Result<Self> {
        let turn = Self {
            git_dir: git_dir.to_path_buf(),
            id: Uuid::new_v4().to_string(),
        };
        let mut live = LiveTurns::lock(git_dir)?;
        let mut rows = live.rows()?;
        rows.push(Row {
            id: turn.id.clone(),
            pid: std::process::id(),
            shared: false,
        });
        if rows.len() > 1 {
            rows.iter_mut().for_each(|row| row.shared = true);
        }
        live.write(&rows)?;
        Ok(turn)
    }

    /// Whether anyone else signed in while this turn ran. A lost record counts as yes.
    pub(super) fn was_shared(&self) -> bool {
        LiveTurns::lock(&self.git_dir)
            .and_then(|mut live| live.rows())
            .ok()
            .and_then(|rows| rows.into_iter().find(|row| row.id == self.id))
            .map_or(true, |row| row.shared)
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let sign_out = || -> io::Result<()> {
            let mut live = LiveTurns::lock(&self.git_dir)?;
            let mut rows = live.rows()?;
            rows.retain(|row| row.id != self.id);
            live.write(&rows)
        };
        let _ = sign_out();
    }
}
