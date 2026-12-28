//! What each turn of a private session brought back, for the user. It has the real names of files,
//! so it lies in `private-vault/` and neither in the database nor in the chat.

use std::fmt;
use std::io::ErrorKind;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{Busy, Error, PrivateWorkspaces, Result, Results};
use crate::trust::write_atomic;

/// The way back from the copy at the end of one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// The run in the database. A fork works in the same copy.
    pub run_id: String,
    /// The last event of the turn.
    pub seq: i64,
    pub at_ms: i64,
    pub brought: Brought,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Brought {
    Back(Results),
    /// Nothing came, or not all of it. The next turn or
    /// [`bring_results_again`](crate::private_chat::bring_results_again) brings the rest.
    Missing {
        /// Without a name of the user.
        why: String,
    },
}

impl PrivateWorkspaces {
    /// Brings the results of a turn back and keeps what came of it. The agent must have stopped.
    pub(crate) fn end_turn(&self, session: &str, run_id: &str, seq: i64) -> Result<Turn> {
        let brought = match self.results(session) {
            Ok(results) => Brought::Back(results),
            Err(why) => Brought::Missing {
                why: why.to_string(),
            },
        };
        let turn = Turn {
            run_id: run_id.to_owned(),
            seq,
            at_ms: crate::clock::now_ms(),
            brought,
        };
        self.keep_turn(session, &turn)?;
        Ok(turn)
    }

    /// Tries again when the results of the newest turn of a run are missing. Otherwise it gives what
    /// is kept for that turn. `last_seq` is the last event of an agent or the user: a turn that
    /// was cut off, or whose end could not be kept, has events after what is kept.
    pub(crate) fn bring_again(&self, session: &str, run_id: &str, last_seq: i64) -> Result<Turn> {
        let turns = self.turns(session)?.into_iter();
        let last = { turns }.rfind(|turn| turn.run_id == run_id && turn.seq >= last_seq);
        match last {
            Some(turn) if matches!(turn.brought, Brought::Back(_)) => Ok(turn),
            last => self.end_turn(session, run_id, last.map_or(last_seq, |turn| turn.seq)),
        }
    }

    /// Every turn that is kept for `session`, oldest first.
    pub fn turns(&self, session: &str) -> Result<Vec<Turn>> {
        match std::fs::read(self.turns_path(session)?) {
            // The error of the parser would repeat a name.
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Damaged),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    fn keep_turn(&self, session: &str, turn: &Turn) -> Result<()> {
        let path = self.turns_path(session)?;
        let _busy = Busy::with(&path)?;
        let mut turns = self.turns(session)?;
        turns.retain(|old| (&old.run_id, old.seq) != (&turn.run_id, turn.seq));
        turns.push(turn.clone());
        let bytes = serde_json::to_vec(&turns).map_err(|_| Error::Damaged)?;
        Ok(write_atomic(&path, &bytes)?)
    }

    /// No name of a session has a point in it, so this is the record of none.
    pub(super) fn turns_path(&self, session: &str) -> Result<PathBuf> {
        Ok(self.record_path(session)?.with_extension("turns.json"))
    }
}

impl fmt::Display for Turn {
    /// Without a name, for the chat.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.brought {
            Brought::Back(results) => write!(
                f,
                "{} came back to your folder with the real names, {} did not.",
                files(results.written.len()),
                results.not_returned.len()
            ),
            Brought::Missing { why } => write!(f, "{why}"),
        }
    }
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".to_owned(),
        _ => format!("{count} files"),
    }
}
