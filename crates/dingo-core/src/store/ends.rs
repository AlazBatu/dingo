//! Why the last turn of a run broke off, and which runs go on by themselves after that. A run that
//! finished its work has no such record.
use super::*;

pub(super) const COLUMNS: [&str; 8] = [
    "ended_at_ms INTEGER",
    "exit_code INTEGER",
    "signal INTEGER",
    "last_error TEXT",
    "stopped_by TEXT",
    // Whether the daemon led the last turn. Only then can a turn start without the user.
    "led_by_daemon INTEGER NOT NULL DEFAULT 0",
    // How often Dingo let the run go on by itself since it last finished something.
    "resumes INTEGER NOT NULL DEFAULT 0",
    "waits_until_ms INTEGER",
];

/// How often Dingo lets a run go on by itself before it finishes something or the user writes. The
/// run may be what stops Dingo.
pub(crate) const MAX_RESUMES: u32 = 3;

/// The message that tells a run to go on.
pub(crate) const RESUMED: &str = "resumed";

/// Codex names the minute of a reset only, and a clock can be a little ahead.
const AFTER_THE_RESET_MS: i64 = 60_000;

/// Whether a run above run `?1` was stopped or is gone. Its record can say so before its status does.
const LEAD_IS_STOPPED: &str = "EXISTS(
    WITH RECURSIVE above(id) AS (
        SELECT parent_run_id FROM runs WHERE id = ?1
        UNION
        SELECT lead.parent_run_id FROM runs lead JOIN above ON lead.id = above.id
    )
    SELECT 1 FROM above LEFT JOIN runs lead ON lead.id = above.id
    WHERE above.id IS NOT NULL
      AND (lead.id IS NULL OR lead.status = 'cancelled' OR lead.stopped_by IN ('user', 'alpha')))";

/// Who ended a turn before the agent was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedBy {
    User,
    Alpha,
    TimeLimit,
    DaemonShutdown,
    /// Nobody said that they did. The agent may also have ended by itself.
    #[serde(other)]
    Unknown,
}

impl StoppedBy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Alpha => "alpha",
            Self::TimeLimit => "time_limit",
            Self::DaemonShutdown => "daemon_shutdown",
            Self::Unknown => "unknown",
        }
    }

    fn stored(name: Option<&str>) -> Self {
        let known = [
            Self::User,
            Self::Alpha,
            Self::TimeLimit,
            Self::DaemonShutdown,
        ];
        let named = known.into_iter().find(|by| Some(by.as_str()) == name);
        named.unwrap_or(Self::Unknown)
    }

    /// Whether somebody decided that this work ends, so that it must not start again by itself.
    pub const fn is_a_decision(self) -> bool {
        matches!(self, Self::User | Self::Alpha)
    }
}

/// What is known about the end of a turn that broke off. What is not known is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnd {
    /// For a run whose Dingo went away, the last time it showed that it was working.
    pub at_ms: i64,
    /// Of the program of the agent. `None` also when that program did not end.
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The last lines of the error, without secrets.
    pub last_error: Option<String>,
    pub stopped_by: StoppedBy,
}

impl RunEnd {
    /// The record with its [`reason`](Self::reason), for the web page and scripts.
    pub fn to_json(&self) -> serde_json::Value {
        let mut json = serde_json::json!(self);
        json["reason"] = self.reason().into();
        json
    }

    /// The reason in one sentence, for a person.
    pub fn reason(&self) -> String {
        const MAX_CHARS: usize = 160;
        let text = match self.stopped_by {
            StoppedBy::User => "You stopped it.",
            StoppedBy::Alpha => "Alpha stopped it.",
            StoppedBy::TimeLimit => "It reached its time limit.",
            StoppedBy::DaemonShutdown => "Dingo closed while it was working.",
            StoppedBy::Unknown => {
                let error = self.last_error.as_deref().and_then(|e| e.lines().next());
                return match (self.signal, self.exit_code, error) {
                    (Some(_), ..) => {
                        "The agent’s program was ended from outside. It is not known by whom."
                            .to_owned()
                    }
                    (None, Some(code), _) => {
                        format!("The agent’s program ended too early, with exit code {code}.")
                    }
                    (None, None, Some(error)) => crate::skipped::clip(error, MAX_CHARS),
                    (None, None, None) => {
                        "It stopped while it was working. The reason is not known.".to_owned()
                    }
                };
            }
        };
        text.to_owned()
    }
}

/// The last lines of `error`, without secrets.
fn last_lines(error: &str) -> Option<String> {
    const MAX_LINES: usize = 5;
    const MAX_CHARS: usize = 1000;
    // First, since a secret that is cut in two is not recognized any more.
    let clean = crate::security::redact_secrets(error);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    let text = lines[lines.len().saturating_sub(MAX_LINES)..].join("\n");
    let extra = text.chars().count().saturating_sub(MAX_CHARS);
    let text: String = text.chars().skip(extra).collect();
    (!text.is_empty()).then_some(text)
}

/// Reads [`RunEnd`] from five columns of a run that begin at `first`.
pub(super) fn from_row(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Option<RunEnd>> {
    let Some(at_ms) = row.get(first)? else {
        return Ok(None);
    };
    Ok(Some(RunEnd {
        at_ms,
        exit_code: row.get(first + 1)?,
        signal: row.get(first + 2)?,
        last_error: row.get(first + 3)?,
        stopped_by: StoppedBy::stored(row.get::<_, Option<String>>(first + 4)?.as_deref()),
    }))
}

/// Keeps the record in step with the status: it is there after a turn that broke off, and
/// nowhere else. What [`SqliteStore::note_end`] and [`SqliteStore::note_stopped_by`] said about
/// the turn becomes part of it.
pub(super) fn follow_status(
    conn: &Connection,
    run_id: &str,
    status: RunStatus,
    error: Option<&str>,
) -> Result<(), StoreError> {
    if status != RunStatus::Waiting {
        conn.execute(
            "UPDATE runs SET waits_until_ms = NULL WHERE id = ?1 AND waits_until_ms IS NOT NULL",
            [run_id],
        )?;
    }
    match status {
        RunStatus::Failed | RunStatus::Cancelled => {
            let error = error
                .filter(|_| status == RunStatus::Failed)
                .and_then(last_lines);
            conn.execute(
                "UPDATE runs SET ended_at_ms = COALESCE(ended_at_ms, ?2), last_error = COALESCE(last_error, ?3),
                    stopped_by = COALESCE(stopped_by, 'unknown') WHERE id = ?1",
                params![run_id, now_ms(), error],
            )?;
        }
        // Somebody can stop a turn before it says that it runs.
        RunStatus::Waiting
        | RunStatus::Queued
        | RunStatus::Running
        | RunStatus::Verifying
        | RunStatus::Reviewing => {
            conn.execute(
                "UPDATE runs SET ended_at_ms = NULL, exit_code = NULL, signal = NULL,
                    last_error = NULL, stopped_by = NULL
                 WHERE id = ?1 AND ended_at_ms IS NOT NULL",
                [run_id],
            )?;
        }
        RunStatus::Completed | RunStatus::ReadyForMerge => {
            conn.execute(
                "UPDATE runs SET ended_at_ms = NULL, exit_code = NULL, signal = NULL,
                    last_error = NULL, stopped_by = NULL, resumes = 0 WHERE id = ?1",
                [run_id],
            )?;
        }
    }
    Ok(())
}

/// Records the end of a run whose Dingo went away. Nobody saw how the agent ended.
pub(super) fn lost(conn: &Connection, run_id: &str, by: StoppedBy) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE runs SET ended_at_ms = COALESCE(heartbeat_at_ms, updated_at_ms),
            stopped_by = COALESCE(stopped_by, ?2) WHERE id = ?1",
        params![run_id, by.as_str()],
    )?;
    Ok(())
}

impl SqliteStore {
    /// Remembers who stops a run that is at work, before the run itself notices. The first one
    /// counts.
    pub fn note_stopped_by(&self, run_id: &str, by: StoppedBy) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET stopped_by = COALESCE(stopped_by, ?2)
             WHERE id = ?1 AND status IN ('queued', 'running', 'verifying', 'reviewing')",
            params![run_id, by.as_str()],
        )?;
        Ok(())
    }

    /// Notes at the start of a turn whether the daemon leads it.
    pub(crate) fn note_turn(&self, run_id: &str, by_daemon: bool) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET led_by_daemon = ?2 WHERE id = ?1",
            params![run_id, by_daemon],
        )?;
        Ok(())
    }

    /// Lets a run whose turn broke off go on by itself at `until_ms`. `false` when it may not: the
    /// daemon did not lead it, somebody stopped it or a lead of it, or it did so too often.
    pub(crate) fn wait_until(
        &self,
        run_id: &str,
        until_ms: i64,
        error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let changed = self.lock_conn()?.execute(
            &format!("UPDATE runs SET status = 'waiting', waits_until_ms = ?2, error = ?3, updated_at_ms = ?4,
                resumes = resumes + 1, ended_at_ms = NULL, exit_code = NULL, signal = NULL,
                last_error = NULL, stopped_by = NULL
             WHERE id = ?1 AND led_by_daemon AND resumes < ?5
               AND status IN ('running', 'verifying', 'reviewing', 'failed')
               AND COALESCE(stopped_by, '') NOT IN ('user', 'alpha')
               AND NOT {LEAD_IS_STOPPED}"),
            params![run_id, until_ms, error, now_ms(), MAX_RESUMES],
        )?;
        Ok(changed == 1)
    }

    /// Whether somebody stopped a lead of the run, or deleted it. Then nobody wants its work.
    pub(crate) fn lead_is_stopped(&self, run_id: &str) -> Result<bool, StoreError> {
        let query = format!("SELECT {LEAD_IS_STOPPED}");
        Ok(self
            .lock_conn()?
            .query_row(&query, [run_id], |row| row.get(0))?)
    }

    /// The runs below `run_id` that wait, at any depth.
    pub(crate) fn waiting_below(&self, run_id: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "WITH RECURSIVE below(id) AS (
                SELECT id FROM runs WHERE parent_run_id = ?1
                UNION
                SELECT run.id FROM runs run JOIN below ON run.parent_run_id = below.id
             )
             SELECT id FROM runs WHERE id IN below AND id <> ?1 AND status = 'waiting'",
        )?;
        let ids = stmt.query_map([run_id], |row| row.get(0))?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    /// Whether the daemon led the last turn of the run, and how often it went on by itself.
    pub(crate) fn resumes(&self, run_id: &str) -> Result<(bool, u32), StoreError> {
        Ok(self.lock_conn()?.query_row(
            "SELECT led_by_daemon, resumes FROM runs WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    pub(crate) fn forget_resumes(&self, run_id: &str) -> Result<(), StoreError> {
        self.lock_conn()?
            .execute("UPDATE runs SET resumes = 0 WHERE id = ?1", [run_id])?;
        Ok(())
    }

    /// Whether a run other than its owner waits to go on in this worktree. One at work holds the
    /// lock of the worktree instead.
    pub(crate) fn waits_in_worktree(&self, owner: &str, folder: &Path) -> Result<bool, StoreError> {
        Ok(self.lock_conn()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs
             WHERE id <> ?1 AND last_exec_dir = ?2 AND status = 'waiting')",
            params![owner, folder.to_string_lossy()],
            |row| row.get(0),
        )?)
    }

    /// The runs whose time to go on has come.
    pub(crate) fn runs_to_resume(&self, now: i64) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT_COLS} FROM runs WHERE status = 'waiting'
               AND waits_until_ms <= ?1 - CASE WHEN error IS NULL THEN 0 ELSE ?2 END
             ORDER BY waits_until_ms"
        ))?;
        let runs = stmt.query_map([now, AFTER_THE_RESET_MS], map_run_row)?;
        Ok(runs.collect::<Result<_, _>>()?)
    }

    /// Stops a run that waits. `false` when it does not wait.
    pub fn stop_waiting(&self, run_id: &str, by: StoppedBy) -> Result<bool, StoreError> {
        let changed = self.lock_conn()?.execute(
            "UPDATE runs SET status = 'cancelled', error = 'cancelled by user', stopped_by = ?2,
                ended_at_ms = ?3, updated_at_ms = ?3, waits_until_ms = NULL
             WHERE id = ?1 AND status = 'waiting'",
            params![run_id, by.as_str(), now_ms()],
        )?;
        if let Some(dir) = self.data_dir().filter(|_| changed == 1) {
            // A full daemon leaves it there, and the next turn would go on with this work.
            let _ = crate::inbox::withdraw(dir, run_id, RESUMED);
        }
        Ok(changed == 1)
    }

    /// Remembers how the agent of a run ended, just before the run takes its final status.
    pub(crate) fn note_end(
        &self,
        run_id: &str,
        exit_code: Option<i32>,
        signal: Option<i32>,
        error: &str,
    ) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE runs SET exit_code = ?2, signal = ?3, last_error = ?4 WHERE id = ?1",
            params![run_id, exit_code, signal, last_lines(error)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(stopped_by: StoppedBy) -> RunEnd {
        RunEnd {
            at_ms: 1,
            exit_code: None,
            signal: None,
            last_error: None,
            stopped_by,
        }
    }

    #[test]
    fn the_reason_says_only_what_is_known() {
        assert_eq!(end(StoppedBy::User).reason(), "You stopped it.");
        assert!(end(StoppedBy::DaemonShutdown).reason().contains("closed"));
        let unknown = end(StoppedBy::Unknown);
        assert!(unknown.reason().contains("not known"));
        let coded = RunEnd {
            exit_code: Some(3),
            ..unknown.clone()
        };
        assert!(coded.reason().contains("exit code 3"));
        let killed = RunEnd {
            signal: Some(9),
            ..unknown.clone()
        };
        assert!(killed.reason().contains("not known by whom"));
        let failed = RunEnd {
            last_error: Some("review rejected\nmore".into()),
            ..unknown
        };
        assert_eq!(failed.reason(), "review rejected");
    }

    #[test]
    fn the_last_lines_are_short_and_hold_no_secret() {
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
        let many: String = (0..50).map(|n| format!("line {n}\n\n")).collect();
        let said = last_lines(&format!("{many}key {key}")).unwrap();
        assert!(said.starts_with("line 46"), "{said}");
        assert!(!said.contains(key), "{said}");
        // Cutting comes after the masking, or the rest of a key would stay.
        let long = format!("{}{key}{}", "x ".repeat(10), " y".repeat(495));
        assert!(!last_lines(&long).unwrap().contains("wxyz0123456789"));
        assert_eq!(last_lines(" \n"), None);
    }

    #[test]
    fn a_stop_counts_for_its_own_turn_only() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.lock_conn()
            .unwrap()
            .execute(
                "INSERT INTO runs (id, project_root, prompt, provider, status, merge_policy, created_at_ms, updated_at_ms)
                 VALUES ('r', '/tmp', 'p', 'claude', 'running', 'manual_approval', 1, 1)",
                [],
            )
            .unwrap();
        let by = || db.get_run("r").unwrap().unwrap().end.map(|e| e.stopped_by);
        db.note_stopped_by("r", StoppedBy::Alpha).unwrap();
        db.note_stopped_by("r", StoppedBy::User).unwrap();
        assert_eq!(by(), None, "it still runs");
        db.transition_run_status("r", RunStatus::Cancelled, None, None)
            .unwrap();
        assert_eq!(by(), Some(StoppedBy::Alpha), "who came first");
        db.note_stopped_by("r", StoppedBy::User).unwrap();
        assert_eq!(by(), Some(StoppedBy::Alpha), "it has ended");

        // The stop came too late for this turn, and says nothing about the next one.
        let step = |to| db.transition_run_status("r", to, None, Some("x"));
        step(RunStatus::Running).unwrap();
        assert_eq!(by(), None);
        db.note_stopped_by("r", StoppedBy::User).unwrap();
        step(RunStatus::Verifying).unwrap();
        step(RunStatus::Completed).unwrap();
        step(RunStatus::Running).unwrap();
        step(RunStatus::Failed).unwrap();
        assert_eq!(by(), Some(StoppedBy::Unknown));
    }
    #[test]
    fn a_database_of_the_version_before_keeps_its_runs() {
        let dir = std::env::temp_dir().join(format!("dingo-v25-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        let failed = "INSERT INTO runs (id, project_root, prompt, provider, status, merge_policy, error, session_id, created_at_ms, updated_at_ms)
             VALUES ('old', '/tmp', 'p', 'claude', 'failed', 'manual_approval', 'boom', 's-1', 1, 1)";
        {
            let db = SqliteStore::open(&path).unwrap();
            let conn = db.lock_conn().unwrap();
            for column in COLUMNS {
                let name = column.split(' ').next().unwrap();
                conn.execute_batch(&format!("ALTER TABLE runs DROP COLUMN {name}"))
                    .unwrap();
            }
            conn.execute_batch(failed).unwrap();
            set_user_version(&conn, 25).unwrap();
        }
        let db = SqliteStore::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let old = db.get_run("old").unwrap().unwrap();
        assert_eq!(old.error.as_deref(), Some("boom"));
        assert_eq!(old.session_id.as_deref(), Some("s-1"));
        assert_eq!(old.end, None, "nobody recorded it, so nothing is made up");
        db.transition_run_status("old", RunStatus::Running, None, None)
            .unwrap();
        db.transition_run_status("old", RunStatus::Failed, None, Some("again"))
            .unwrap();
        let end = db.get_run("old").unwrap().unwrap().end.unwrap();
        assert_eq!(end.last_error.as_deref(), Some("again"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_lost_its_dingo_says_whether_that_was_the_daemon() {
        const DEAD: u32 = 1_999_999;
        let dir = std::env::temp_dir().join(format!("dingo-lost-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let db = SqliteStore::open(&dir.join("state.db")).unwrap();
        let add = |id: &str, pid: u32| {
            db.lock_conn()
                .unwrap()
                .execute(
                    "INSERT INTO runs (id, project_root, prompt, provider, status, merge_policy, created_at_ms, updated_at_ms, pid, heartbeat_at_ms)
                     VALUES (?1, '/tmp', 'p', 'claude', 'running', 'manual_approval', 1, 1, ?2, 77)",
                    params![id, pid],
                )
                .unwrap();
        };
        let end = |id: &str| db.get_run(id).unwrap().unwrap().end.unwrap();
        add("of-daemon", DEAD);
        add("of-terminal", DEAD - 1);
        add("stopped", DEAD);
        db.note_cancel("stopped").unwrap();
        db.recover_stale_runs(Some(DEAD)).unwrap();
        assert_eq!(end("of-daemon").stopped_by, StoppedBy::DaemonShutdown);
        assert_eq!(end("of-daemon").at_ms, 77, "when it last showed itself");
        assert_eq!(end("of-daemon").last_error, None);
        assert_eq!(end("of-terminal").stopped_by, StoppedBy::Unknown);
        assert_eq!(end("stopped").stopped_by, StoppedBy::User);

        // Another command can find them before the next daemon does.
        fs::write(dir.join("daemon.pid"), DEAD.to_string()).unwrap();
        add("of-daemon-2", DEAD);
        add("of-terminal-2", DEAD - 1);
        db.recover_stale_direct_runs(0).unwrap();
        assert_eq!(end("of-daemon-2").stopped_by, StoppedBy::DaemonShutdown);
        assert_eq!(end("of-terminal-2").stopped_by, StoppedBy::Unknown);
        let _ = fs::remove_dir_all(&dir);
    }
}
