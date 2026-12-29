//! Undoing turns: the conversation, and on request the files the turns changed.
//!
//! The rule for files: an undo puts back what the undone turns changed and nothing else.
//!
//! - [`TurnRecorder`] records what a turn changed, as the difference between the work tree
//!   before and after it. What the user edits in the same directory *during* a turn counts to
//!   the turn, because nothing tells the two apart. A run that may not write has no changes.
//! - A file is put back only while it still holds what the turn left in it. If one was changed
//!   since, the undo is refused, names it, and changes nothing. So nobody has to be asked who
//!   else worked in the directory since.
//! - What comes back are the exact bytes, whatever git filters or line-ending rules say. A
//!   file Dingo has no copy of, such as a very large one, refuses the undo by name if the turn
//!   changed it.
//! - Files with unknown old content are never touched: ignored ones and those in submodules
//!   and nested repositories.
//! - The user's own branch never moves. A turn during which it did move cannot be undone. In a
//!   worktree Dingo created, the branch goes back if only commits of the undone turns are
//!   dropped, and gets a commit that takes the changes back otherwise.
//! - The replaced files stay recoverable under `refs/dingo/trash/undo-*`.
//! - A turn that could not be recorded has a checkpoint that says so, and refuses.

mod changes;
mod exact;
mod git;
mod live_turns;
mod swap;
mod undo;

use std::fmt::Write as _;
use std::path::Path;

use uuid::Uuid;

pub use changes::Writes;
pub(crate) use git::to_path;

use crate::adapter::AgentEvent;
use crate::engine::{
    active_transcript, marked, user_message, EngineError, BROUGHT_BACK, TAKEN_BACK,
};
use crate::private_chat::Accepted;
use crate::store::ends::StoppedBy;
use crate::store::{now_ms, CheckpointRecord, RunRecord, SqliteStore, StoreError, StoredEvent};
use crate::workspace::WorkspaceError;
use changes::OpenTurn;
use undo::LockedWorkTree;

/// Records what a turn changes in its work tree, from [`Self::start`] to [`Self::finish`] or
/// until it is dropped. A turn that dies in between leaves a checkpoint without an end, which
/// cannot restore files.
pub struct TurnRecorder<'a> {
    store: &'a SqliteStore,
    checkpoint_id: i64,
    turn: Result<OpenTurn, EngineError>,
    finished: bool,
    /// The turn writes no files, so nobody has to know that it cannot be undone.
    writes_nothing: bool,
}

impl<'a> TurnRecorder<'a> {
    /// Starts recording in `dir`. A turn without a user message has no `turn_seq`: it counts
    /// to the one before it. `None` when there is nothing to record on, such as outside git.
    pub fn start(
        store: &'a SqliteStore,
        dir: &Path,
        run_id: &str,
        turn_seq: Option<u32>,
        writes: Writes,
    ) -> Option<Self> {
        let recorder = Self::try_start(store, dir, run_id, turn_seq, writes);
        recorder.unwrap_or_else(|err| {
            eprintln!(
                "dingo: the files of this turn cannot be undone later: {}",
                reason(&err)
            );
            None
        })
    }

    fn try_start(
        store: &'a SqliteStore,
        dir: &Path,
        run_id: &str,
        turn_seq: Option<u32>,
        writes: Writes,
    ) -> Result<Option<Self>, EngineError> {
        let newest = store.list_checkpoints(run_id)?.into_iter().next();
        let started = |checkpoint_id, turn: Result<OpenTurn, EngineError>| {
            if let Err(err) = &turn {
                store.set_checkpoint_problem(checkpoint_id, &reason(err))?;
            }
            Ok(Some(Self {
                store,
                checkpoint_id,
                turn,
                finished: false,
                writes_nothing: writes == Writes::Nothing,
            }))
        };
        let turn_seq = match (turn_seq, &newest) {
            (Some(turn_seq), _) => turn_seq,
            (None, Some(newest)) => {
                let Some(end) = &newest.end_sha else {
                    // Its changes are unknown already, and stay so.
                    return Ok(None);
                };
                store.set_checkpoint_end(newest.id, None)?;
                let taken_in = newest.exec_dir.as_deref().map(std::fs::canonicalize);
                if !matches!((taken_in, std::fs::canonicalize(dir)), (Some(Ok(a)), Ok(b)) if a == b)
                {
                    let moved = "it went on in another directory".to_owned();
                    return started(newest.id, Err(refused(moved)));
                }
                let turn = OpenTurn::begin(dir, &newest.ref_name, writes, Some(end));
                return started(newest.id, turn.map_err(Into::into));
            }
            (None, None) => turns_so_far(store, run_id)?,
        };
        let is_git = git::Git::at(dir).line(&["rev-parse", "--git-dir"]).is_ok();
        if !is_git && newest.is_none() {
            return Ok(None);
        }
        let short_id: String = run_id.chars().take(8).collect();
        let ref_name = format!(
            "refs/dingo/checkpoints/{short_id}/{turn_seq}-{}",
            Uuid::new_v4()
        );
        let turn = OpenTurn::begin(dir, &ref_name, writes, None).map_err(EngineError::from);
        let (start, work_tree) = match &turn {
            Ok(turn) => (Some(turn.start.as_str()), turn.work_tree.as_path()),
            Err(_) => (None, dir),
        };
        let label = format!("turn {turn_seq}");
        let checkpoint =
            store.record_checkpoint(run_id, turn_seq, &ref_name, start, &label, work_tree)?;
        started(checkpoint.id, turn)
    }

    /// Whether the turn has changed files or committed something so far.
    pub(crate) fn has_changes(&self) -> bool {
        let turn = self.turn.as_ref();
        turn.is_ok_and(|turn| turn.has_changes().unwrap_or(false))
    }

    /// Ends the record. Returns what the user has to know about undoing this turn, if anything.
    pub fn finish(mut self) -> Option<String> {
        self.close()
    }

    fn close(&mut self) -> Option<String> {
        if std::mem::replace(&mut self.finished, true) {
            return None;
        }
        let turn = std::mem::replace(&mut self.turn, Err(refused(String::new())));
        let ended = turn.and_then(|turn| {
            let closed = turn.finish().map_err(EngineError::from);
            closed
                .and_then(|closed| {
                    self.store
                        .set_checkpoint_end(self.checkpoint_id, Some(&closed.end))?;
                    Ok(closed.without_copy)
                })
                .inspect_err(|err| {
                    let _ = self
                        .store
                        .set_checkpoint_problem(self.checkpoint_id, &reason(err));
                })
        });
        match ended {
            Ok(without_copy) if without_copy.is_empty() => None,
            Ok(without_copy) => Some(format!(
                "this turn changed files that Dingo keeps no copy of, too large or not readable: {}. Its file changes cannot be undone while they are changed",
                undo::listed(&without_copy)
            )),
            Err(_) if self.writes_nothing => None,
            Err(err) => Some(format!("the file changes of this turn cannot be undone: {}", reason(&err))),
        }
    }
}

impl Drop for TurnRecorder<'_> {
    fn drop(&mut self) {
        if let Some(notice) = self.close() {
            eprintln!("dingo: {notice}");
        }
    }
}

/// How many user messages a run had.
fn turns_so_far(store: &SqliteStore, run_id: &str) -> Result<u32, EngineError> {
    let (prompt, events) = active_transcript(store.list_events(run_id)?);
    let prompt = prompt
        && store
            .get_run(run_id)?
            .is_some_and(|run| !run.prompt.is_empty());
    let messages = events.iter().filter(|event| user_message(event)).count();
    Ok(messages as u32 + u32::from(prompt))
}

/// Takes back the undos that a dead process left halfway, wherever Dingo recorded turns.
pub fn settle_interrupted_undos(store: &SqliteStore) {
    for dir in store.checkpoint_dirs().unwrap_or_default() {
        if let Err(err) = swap::settle_if_idle(&dir) {
            eprintln!("dingo: {}: {err}", dir.display());
        }
    }
}

/// Deletes a checkpoint's ref in the repository of `dir`, so that git can reclaim it.
pub(crate) fn delete_ref(dir: &Path, ref_name: &str) {
    let _ = git::Git::at(dir).line(&["update-ref", "-d", ref_name]);
}

/// Which messages to take back: `before_seq` and everything after it.
pub(crate) struct Messages {
    prompt: bool,
    active: Vec<StoredEvent>,
    before_seq: i64,
    last_seq: i64,
    /// The turn that `before_seq` started.
    turn: u32,
}

impl Messages {
    /// `seen_seq` is the newest event the user has seen. What the agent did since then goes
    /// with its message, but words of the user that came from elsewhere refuse the undo. `own`
    /// are messages the user has just sent, which may have been recorded since.
    pub(crate) fn find(
        store: &SqliteStore,
        run: &RunRecord,
        before_seq: i64,
        seen_seq: i64,
        own: &[Accepted],
    ) -> Result<Self, EngineError> {
        let refused = |why: &str| Err(StoreError::InvalidData(why.to_owned()).into());
        let events = store.list_events(&run.id)?;
        let last_seq = events.last().map_or(-1, |e| e.seq);
        let (prompt, active) = active_transcript(events);
        let prompt = prompt && !run.prompt.is_empty();
        let is_there = before_seq == -1 && prompt
            || active
                .iter()
                .any(|e| e.seq == before_seq && user_message(e));
        if !is_there {
            return refused("This message is no longer in the chat.");
        }
        let is_own = |e: &StoredEvent| {
            matches!(&e.event, AgentEvent::TextDelta { text }
                if own.iter().any(|sent| sent.text().trim() == text.trim()))
        };
        if active
            .iter()
            .any(|e| e.seq > seen_seq && user_message(e) && !is_own(e))
        {
            return refused("A new message came into this chat. Read it, then try again.");
        }
        let earlier = active
            .iter()
            .filter(|e| e.seq < before_seq && user_message(e));
        let turn = match before_seq {
            -1 => 1,
            _ => 1 + u32::from(prompt) + earlier.count() as u32,
        };
        Ok(Self {
            prompt,
            active,
            before_seq,
            last_seq,
            turn,
        })
    }

    /// What was said before them, for an agent that starts afresh.
    fn context(&self, run: &RunRecord) -> String {
        let earlier = self.active.iter().take_while(|e| e.seq < self.before_seq);
        what_was_said(run, self.prompt && self.before_seq >= 0, earlier)
    }

    /// The checkpoint of the turn they start with.
    fn checkpoint(
        &self,
        store: &SqliteStore,
        run: &RunRecord,
    ) -> Result<Option<CheckpointRecord>, EngineError> {
        let mut all = store.list_checkpoints(&run.id)?;
        all.retain(|cp| cp.turn_seq == self.turn && cp.exec_dir.is_some());
        Ok(all.pop())
    }

    /// Takes them out of the conversation, and puts back the files they changed when
    /// `restore_files` says so. Returns the marker that [`bring_back`] takes.
    pub(crate) fn take_back(
        self,
        store: &SqliteStore,
        run: &RunRecord,
        restore_files: bool,
    ) -> Result<i64, EngineError> {
        refuse_working_run(store, run)?;
        let mut files = "kept".to_owned();
        if restore_files {
            let Some(cp) = self.checkpoint(store, run)? else {
                return Err(refused(
                    "Dingo has no record of what this turn changed".to_owned(),
                ));
            };
            files = match undo_files(store, &cp)? {
                Some(notice) => format!("restored; {notice}"),
                None => "restored".to_owned(),
            };
        }
        let marker = format!("{TAKEN_BACK}{}; files {files}]", self.before_seq);
        let context = self.context(run);
        store.record_message_rewind(&run.id, self.last_seq, &context, &marker, self.turn)?;
        // It would go on with what is undone.
        store.stop_waiting(&run.id, StoppedBy::User)?;
        Ok(self.last_seq + 1)
    }

    /// The files that [`Self::take_back`] can put back, by their path in the project. Empty
    /// when there are none, and also when the undo would be refused or nothing was recorded.
    pub(crate) fn changed_files(
        &self,
        store: &SqliteStore,
        run: &RunRecord,
    ) -> Result<Vec<String>, EngineError> {
        let Some(cp) = self.checkpoint(store, run)? else {
            return Ok(Vec::new());
        };
        let dir = cp.exec_dir.clone().expect("checked by checkpoint()");
        let mut ends = Vec::new();
        let mut open = None;
        for turn in store.list_checkpoints(&run.id)? {
            if turn.id < cp.id {
                continue;
            }
            match recorded_end(&turn, &cp) {
                Ok(end) => ends.push(end),
                // The turn under way gets its end when it is stopped.
                Err(_)
                    if ends.is_empty()
                        && turn.problem.is_none()
                        && turn.exec_dir == cp.exec_dir
                        && !turn.commit_sha.is_empty()
                        && !run.status.is_terminal() =>
                {
                    open = Some(turn.commit_sha);
                }
                Err(_) => return Ok(Vec::new()),
            }
        }
        Ok(undo::changed_files(&dir, &ends, open.as_deref()).unwrap_or_default())
    }
}

/// The conversation in words, for an agent that has no session to go on with. The most recent
/// part is kept within a bounded budget, without a model call.
fn what_was_said<'e>(
    run: &RunRecord,
    prompt: bool,
    events: impl Iterator<Item = &'e StoredEvent>,
) -> String {
    let mut context = String::new();
    if prompt {
        let _ = writeln!(context, "user: {}", run.prompt);
    }
    for ev in events {
        if let AgentEvent::TextDelta { text } = &ev.event {
            let _ = writeln!(context, "{}: {}", ev.role, text);
        }
    }
    if context.len() > 32000 {
        let mut start = context.len() - 32000;
        while !context.is_char_boundary(start) {
            start += 1;
        }
        context.drain(..start);
    }
    context
}

/// The files that taking back the message `before_seq` can put back.
pub fn files_to_put_back(
    store: &SqliteStore,
    run: &RunRecord,
    before_seq: i64,
) -> Result<Vec<String>, EngineError> {
    Messages::find(store, run, before_seq, i64::MAX, &[])?.changed_files(store, run)
}

/// Brings back the messages that the newest undo has taken, and drops what was said since.
/// The files stay as they are, so an undo that had put files back cannot be undone.
pub(crate) fn bring_back(
    store: &SqliteStore,
    run: &RunRecord,
    marker: i64,
) -> Result<(), EngineError> {
    let events = store.list_events(&run.id)?;
    let files_kept = events.iter().any(|e| {
        e.seq == marker
            && matches!(&e.event, AgentEvent::Completed { summary: Some(s) } if s.ends_with("; files kept]"))
    });
    if !files_kept {
        return Err(cannot_come_back());
    }
    put_messages_back(store, run, marker, events)
}

/// The same when the message that replaces them did not get into the conversation, whatever
/// became of the files. `false` when it did: then the undo stands.
pub(crate) fn bring_back_unreplaced(
    store: &SqliteStore,
    run: &RunRecord,
    marker: i64,
) -> Result<bool, EngineError> {
    let events = store.list_events(&run.id)?;
    if is_replaced(&events, marker) {
        return Ok(false);
    }
    put_messages_back(store, run, marker, events)?;
    Ok(true)
}

/// Whether the user has said something since the undo that wrote `marker`.
pub(crate) fn is_replaced(events: &[StoredEvent], marker: i64) -> bool {
    events.iter().any(|e| e.seq > marker && user_message(e))
}

fn cannot_come_back() -> EngineError {
    StoreError::InvalidData("These messages cannot be brought back any more.".into()).into()
}

fn put_messages_back(
    store: &SqliteStore,
    run: &RunRecord,
    marker: i64,
    events: Vec<StoredEvent>,
) -> Result<(), EngineError> {
    refuse_working_run(store, run)?;
    let is_mark =
        |e: &&StoredEvent| marked(e, TAKEN_BACK).is_some() || marked(e, BROUGHT_BACK).is_some();
    if events.iter().rev().find(is_mark).map(|e| e.seq) != Some(marker) {
        return Err(cannot_come_back());
    }
    let last_seq = events.last().map_or(-1, |e| e.seq);
    let before = events.into_iter().take_while(|e| e.seq < marker).collect();
    let (prompt, active) = active_transcript(before);
    let digest = what_was_said(run, prompt && !run.prompt.is_empty(), active.iter());
    if !store.record_messages_back(&run.id, marker, last_seq, &digest)? {
        return Err(cannot_come_back());
    }
    store.stop_waiting(&run.id, StoppedBy::User)?;
    Ok(())
}

/// Undoes the last `steps` turns of a run. With `revert_files` the files those turns changed
/// are put back too, or nothing happens at all when that is refused. Without it only the
/// conversation history and provider session are reset; files and checkpoints stay.
pub fn rewind_run_with_options(
    store: &SqliteStore,
    run_id_or_prefix: &str,
    steps: usize,
    revert_files: bool,
) -> Result<CheckpointRecord, EngineError> {
    let run = store
        .find_run_by_prefix(run_id_or_prefix)?
        .ok_or_else(|| StoreError::RunNotFound(run_id_or_prefix.to_owned()))?;
    refuse_working_run(store, &run)?;
    let checkpoints = store.list_checkpoints(&run.id)?;
    if revert_files && checkpoints.is_empty() {
        return Err(refused(format!(
            "no file changes are recorded for run '{}'",
            run.id
        )));
    }

    let selected = if checkpoints.is_empty() {
        None
    } else {
        let idx = steps.saturating_sub(1).min(checkpoints.len() - 1);
        Some(checkpoints[idx].clone())
    };

    let mut notice = None;
    if revert_files {
        let cp = selected.as_ref().expect("checkpoints checked above");
        notice = undo_files(store, cp)?;
        store.delete_checkpoints_since(&run.id, cp.id)?;
    }
    store.clear_run_session_id(&run.id)?;
    store.clear_conversation_history(&run.id)?;
    store.stop_waiting(&run.id, StoppedBy::User)?;

    let seq = store.next_event_seq(&run.id)?;
    let mut summary = match (&selected, revert_files) {
        (Some(cp), true) => {
            let short_sha = &cp.commit_sha[..cp.commit_sha.len().min(8)];
            format!(
                "[rewound to {} ({short_sha}); session reset so next turn starts fresh]",
                cp.label
            )
        }
        (Some(cp), false) => format!(
            "[rewound conversation to {} (files kept); session reset so next turn starts fresh]",
            cp.label
        ),
        (None, false) => {
            "[rewound conversation (files kept); session reset so next turn starts fresh]"
                .to_owned()
        }
        (None, true) => unreachable!("revert_files requires a checkpoint"),
    };
    if let Some(notice) = notice {
        summary.push_str(&format!("\n[{notice}]"));
    }
    store.append_event(
        &run.id,
        seq,
        "system",
        &AgentEvent::Completed {
            summary: Some(summary),
        },
    )?;

    Ok(selected.unwrap_or_else(|| CheckpointRecord {
        id: 0,
        run_id: run.id.clone(),
        turn_seq: 0,
        ref_name: String::new(),
        commit_sha: String::new(),
        label: "conversation".to_owned(),
        created_at_ms: now_ms(),
        exec_dir: None,
        end_sha: None,
        problem: None,
    }))
}

fn refused(why: String) -> EngineError {
    WorkspaceError::RewindRefused(why).into()
}

/// What went wrong, for the user: a sentence of its own comes without where it came from.
pub(crate) fn told(err: &EngineError) -> String {
    match err {
        EngineError::Store(StoreError::InvalidData(why)) => why.clone(),
        EngineError::Workspace(WorkspaceError::RewindRefused(why)) => format!(
            "The files could not be put back: {why}. The chat and the files are unchanged. You can go on without the files."
        ),
        err => err.to_string(),
    }
}

/// What went wrong, without the advice of [`WorkspaceError::RewindRefused`].
fn reason(err: &EngineError) -> String {
    match err {
        EngineError::Workspace(WorkspaceError::RewindRefused(why)) => why.clone(),
        EngineError::Workspace(err) => err.to_string(),
        err => err.to_string(),
    }
}

fn refuse_working_run(store: &SqliteStore, run: &RunRecord) -> Result<(), EngineError> {
    if store.is_run_working(&run.id)? {
        return Err(StoreError::InvalidData(
            "The agent of this session is working. Stop it first, then try again.".into(),
        )
        .into());
    }
    Ok(())
}

/// Puts back the files that the turn of `cp` and all later turns of its run changed. Returns
/// what the user has to know about an undo that worked.
fn undo_files(store: &SqliteStore, cp: &CheckpointRecord) -> Result<Option<String>, EngineError> {
    let Some(dir) = cp.exec_dir.as_deref() else {
        return Err(refused(
            "an older Dingo ran this turn and did not record its file changes".to_owned(),
        ));
    };
    let recorded = |turns: &[CheckpointRecord]| -> Result<Vec<String>, EngineError> {
        turns.iter().map(|turn| recorded_end(turn, cp)).collect()
    };
    let turns_since = || -> Result<Vec<CheckpointRecord>, EngineError> {
        let mut turns = store.list_checkpoints(&cp.run_id)?;
        turns.retain(|turn| turn.id >= cp.id);
        Ok(turns)
    };
    // The directory may be gone, and nothing has to be locked to see that a record is missing.
    recorded(&turns_since()?)?;
    let locked = LockedWorkTree::lock(dir)?;
    // Read again under the locks: a turn may have started in between.
    if let Some(run) = store.get_run(&cp.run_id)? {
        refuse_working_run(store, &run)?;
    }
    let turns = turns_since()?;
    if turns.last().map(|turn| turn.id) != Some(cp.id) {
        return Err(refused("the checkpoint no longer exists".to_owned()));
    }
    Ok(locked.undo(&recorded(&turns)?)?)
}

/// The commit that lists what `turn` changed, for an undo that goes back to `cp`.
fn recorded_end(turn: &CheckpointRecord, cp: &CheckpointRecord) -> Result<String, EngineError> {
    let CheckpointRecord { label, .. } = turn;
    if turn.exec_dir.is_none() {
        return Err(refused(format!(
            "an older Dingo ran {label} and did not record its file changes, so files cannot go back past it"
        )));
    }
    if let Some(end) = &turn.end_sha {
        if turn.exec_dir == cp.exec_dir {
            return Ok(end.clone());
        }
        return Err(refused(format!(
            "{label} worked in another directory; undo the turns from {label} on first"
        )));
    }
    let why = turn.problem.as_deref();
    let why = why.unwrap_or("it was interrupted before its end was recorded");
    let hint = match turn.commit_sha.get(..8) {
        Some(start) => format!(". `git diff {start}` compares with the files before it"),
        None => String::new(),
    };
    Err(refused(format!(
        "the file changes of {label} are not known: {why}{hint}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_undo_restores_only_the_selected_checkpoint() {
        let repo = std::env::temp_dir().join(format!("dingo-message-undo-{}", Uuid::new_v4()));
        std::fs::create_dir(&repo).unwrap();
        let git = git::Git::at(&repo);
        let file = repo.join("message.txt");
        std::fs::write(&file, "before").unwrap();
        git.line(&["init", "-b", "main"]).unwrap();
        git.line(&["add", "message.txt"]).unwrap();
        let user = ["-c", "user.name=test", "-c", "user.email=test@localhost"];
        git.line(&[&user[..], &["commit", "-m", "init"]].concat())
            .unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let run = crate::store::tests::sample_run("edit", 100);
        store.insert_run(&run).unwrap();

        let recorder = TurnRecorder::start(&store, &repo, &run.id, Some(1), Writes::UserCheckout);
        std::fs::write(&file, "after").unwrap();
        // The turn goes on, so its record has no end yet.
        let at_work = RunRecord {
            status: crate::engine::RunStatus::Running,
            ..run.clone()
        };
        std::fs::write(repo.join("new.txt"), "new").unwrap();
        let so_far = files_to_put_back(&store, &at_work, -1).unwrap();
        assert_eq!(so_far, ["message.txt", "new.txt"]);
        drop(recorder.expect("record the turn"));
        // The next turn is under way, and has changed nothing so far.
        let next = TurnRecorder::start(&store, &repo, &run.id, Some(2), Writes::UserCheckout);
        assert_eq!(files_to_put_back(&store, &at_work, -1).unwrap(), so_far);
        drop(next.expect("record the turn"));
        assert_eq!(files_to_put_back(&store, &run, -1).unwrap(), so_far);
        let messages = || Messages::find(&store, &run, -1, -1, &[]).unwrap();
        messages().take_back(&store, &run, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        assert!(store.list_checkpoints(&run.id).unwrap().is_empty());
        assert!(!active_transcript(store.list_events(&run.id).unwrap()).0);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
