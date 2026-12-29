//! User and Alpha routines. The project schedules.toml interface retains its UTC semantics.
use super::*;
use crate::cli_settings::{plain_path, without_verbatim_prefix};
use crate::schedule::{self, CronSpec};
use serde_json::{json, Value};

/// The `error` of a history row whose run never started, because Dingo or the computer was off
/// or the run before it was still working.
const MISSED: &str = "Missed";
/// A frequent routine misses more runs in a night than anybody wants to look at.
const MAX_MISSED: usize = 100;
/// How far ahead to look for a date that matches, so that 29 February is always found.
const HORIZON: i64 = 8 * 366 * 86_400;
/// The longest time a caller can ask for at once, in seconds.
const MAX_RANGE: i64 = 62 * 86_400;
/// A routine that is due more often than this in a day has no single planned times to show.
const OFTEN_PER_DAY: usize = 4;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS routines(
 id TEXT PRIMARY KEY,name TEXT NOT NULL,bot TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
 project TEXT,cron TEXT NOT NULL,prompt TEXT NOT NULL,author TEXT NOT NULL,
 enabled INTEGER NOT NULL DEFAULT 1,checked INTEGER NOT NULL,manual INTEGER NOT NULL DEFAULT 0,
 revision INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS routine_history(
 id INTEGER PRIMARY KEY,routine TEXT NOT NULL REFERENCES routines(id) ON DELETE CASCADE,
 due INTEGER NOT NULL,started INTEGER NOT NULL,run_id TEXT,error TEXT);
CREATE INDEX IF NOT EXISTS routine_events ON routine_history(routine,id);";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    name: String,
    bot: String,
    /// Five fields in local time. Either this or `at`.
    cron: Option<String>,
    /// One local date and time, `YYYY-MM-DDTHH:MM`.
    at: Option<String>,
    prompt: String,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Save {
        id: Option<String>,
        project: Option<PathBuf>,
        spec: Spec,
    },
    Enable {
        id: String,
        enabled: bool,
    },
    Run {
        id: String,
    },
    /// Leaves out the next planned run, or takes that back.
    Skip {
        id: String,
        skip: bool,
    },
    Delete {
        id: String,
    },
}
pub(crate) struct Job {
    pub id: String,
    pub bot: String,
    pub project: Option<PathBuf>,
    pub prompt: String,
    revision: i64,
    checked: i64,
    manual: bool,
    cron: String,
    at: Option<i64>,
}

pub fn schema(key: &str) -> Value {
    json!({"name":"create_routine","description":"Alpha only. Schedule a task only on explicit user request: recurring with cron, or once with at. Uses the current project (none for a direct chat), system local time, five-field cron and the chosen bot's default route.",
 (key):{"type":"object","properties":{"name":{"type":"string"},"bot":{"type":"string","description":"Exact bot ID"},"cron":{"type":"string","description":"minute hour day month weekday, for a recurring task"},"at":{"type":"string","description":"Local date and time like 2030-01-31T09:00, for a task that runs once. Replaces cron."},"prompt":{"type":"string"}},"required":["name","bot","prompt"]}})
}

// Compare local calendar minutes. SQLite uses the OS time zone on all desktop targets.
fn local(conn: &Connection, t: i64) -> Result<i64, StoreError> {
    Ok(
        conn.query_row("SELECT unixepoch(?,'unixepoch','localtime')", [t], |r| {
            r.get(0)
        })?,
    )
}
/// Up to `limit` due times after `after` and up to `until`, the latest first with `newest_first`.
fn occurrences(
    conn: &Connection,
    spec: &CronSpec,
    after: i64,
    until: i64,
    newest_first: bool,
    limit: usize,
) -> Result<Vec<i64>, StoreError> {
    let minute = |t: i64| t - t.rem_euclid(60);
    let mut found = Vec::new();
    let mut cursor = if newest_first {
        minute(until)
    } else {
        minute(after) + 60
    };
    // Evaluate each local wall-clock minute only once on a fall-back transition.
    let mut offset = local(conn, cursor)? - cursor;
    let mut changing = true;
    while found.len() < limit && cursor > after && cursor <= until {
        if cursor.rem_euclid(3600) == if newest_first { 3540 } else { 0 } {
            let end = cursor + if newest_first { -3540 } else { 3540 };
            offset = local(conn, cursor)? - cursor;
            changing = local(conn, end)? - end != offset;
        } else if changing {
            offset = local(conn, cursor)? - cursor;
        }
        let (_, month, day, hour, min, dow) = schedule::utc_parts(cursor + offset);
        if spec.matches(min, hour, day, month, dow) {
            let wall = local(conn, cursor)?;
            let (_, m, d, h, i, w) = schedule::utc_parts(wall);
            let previous_offset = local(conn, cursor - 86400)? - (cursor - 86400);
            let earlier = wall - previous_offset;
            if spec.matches(i, h, d, m, w) && !(earlier < cursor && local(conn, earlier)? == wall) {
                found.push(cursor);
            }
        }
        cursor += if newest_first { -60 } else { 60 };
    }
    Ok(found)
}
fn next_due(conn: &Connection, spec: &CronSpec, after: i64) -> Result<Option<i64>, StoreError> {
    Ok(occurrences(conn, spec, after, after + HORIZON, false, 1)?.pop())
}
/// Reads `YYYY-MM-DDTHH:MM` as local time. SQLite takes many other forms and also dates that do
/// not exist, so the value has to read back the same.
fn local_time(conn: &Connection, text: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT unixepoch(?1,'utc') WHERE strftime('%Y-%m-%dT%H:%M',?1)=?1",
            [text],
            |r| r.get(0),
        )
        .optional()?)
}
const RUNS: &str = "SELECT h.routine,h.due,h.started,h.run_id,h.error,r.status,r.error FROM routine_history h LEFT JOIN runs r ON r.id=h.run_id";
fn run_json(row: &rusqlite::Row) -> rusqlite::Result<Value> {
    let error: Option<String> = row.get(4)?;
    let missed = error.as_deref() == Some(MISSED);
    Ok(
        json!({"routine":row.get::<_,String>(0)?,"due":row.get::<_,i64>(1)?,"started":row.get::<_,i64>(2)?,"run_id":row.get::<_,Option<String>>(3)?,"error":error.or(row.get(6)?),"status":row.get::<_,Option<String>>(5)?,"missed":missed}),
    )
}
fn err(e: impl ToString) -> StoreError {
    StoreError::InvalidData(e.to_string())
}
impl SqliteStore {
    fn save_routine(
        &self,
        id: Option<String>,
        project: Option<PathBuf>,
        spec: Spec,
        author: &str,
        now: i64,
    ) -> Result<String, StoreError> {
        let name = spec.name.trim();
        let prompt = spec.prompt.trim();
        if name.is_empty()
            || name.chars().count() > 80
            || prompt.is_empty()
            || prompt.chars().count() > 6000
            || spec.cron.as_ref().is_some_and(|cron| cron.len() > 120)
        {
            return Err(err(
                "Use a name up to 80 characters and a prompt up to 6000 characters",
            ));
        }
        let project = project
            .map(|p| {
                p.canonicalize()
                    .ok()
                    .filter(|p| p.is_dir())
                    .ok_or_else(|| err("Project unavailable"))
            })
            .transpose()?;
        let bot = self.bot_snapshot(&spec.bot, None)?;
        if bot.profile.archived {
            return Err(err("Bot archived"));
        }
        if let Some(root) = &project {
            bot.check_project(root)?;
            self.refuse_to_keep(root, "A routine")?;
        }
        let project = project.map(|p| plain_path(p).to_string_lossy().into_owned());
        let conn = self.lock_conn()?;
        let (cron, at) = match (spec.cron, spec.at) {
            (Some(cron), None) => {
                let cron = cron.trim().to_owned();
                let parsed = schedule::parse(&cron).map_err(err)?;
                if next_due(&conn, &parsed, now)?.is_none() {
                    return Err(err("Schedule has no matching date"));
                }
                (cron, None)
            }
            (None, Some(at)) => {
                let at = local_time(&conn, at.trim())?
                    .ok_or_else(|| err("Write the date and time like 2030-01-31T09:00"))?;
                if at <= now {
                    return Err(err("Choose a time in the future"));
                }
                // A daemon from before the upgrade keeps running and reads only `cron`. The same
                // date in cron form makes it start this routine on time.
                let (_, month, day, hour, minute, _) = schedule::utc_parts(local(&conn, at)?);
                (format!("{minute} {hour} {day} {month} *"), Some(at))
            }
            _ => return Err(err("Choose either a repeating schedule or one time")),
        };
        if let Some(id) = id {
            // Only a new time starts the schedule afresh and wakes a routine that ran once.
            let n = conn.execute(
                "UPDATE routines SET name=?1,bot=?2,project=?3,prompt=?4,cron=?5,at=?6,manual=0,revision=revision+1,
                  checked=CASE WHEN cron=?5 AND at IS ?6 THEN checked ELSE ?7 END,
                  enabled=CASE WHEN at<=?7 THEN 1 ELSE enabled END
                 WHERE id=?8",
                params![name, spec.bot, project, prompt, cron, at, now, id],
            )?;
            if n != 1 {
                return Err(err("Routine not found"));
            }
            Ok(id)
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            conn.execute("INSERT INTO routines(id,name,bot,project,cron,at,prompt,author,checked) VALUES(?,?,?,?,?,?,?,?,?)",params![id,name,spec.bot,project,cron,at,prompt,author,now])?;
            Ok(id)
        }
    }
    pub(crate) fn alpha_routine(&self, run_id: &str, input: Value) -> Result<String, StoreError> {
        let r = self.get_run(run_id)?.ok_or_else(|| err("Missing run"))?;
        if r.parent_run_id.is_some()
            || r.bot_id.as_deref() != Some("alpha")
            || !matches!(r.trigger.as_deref(), Some("user" | "bot_chat"))
        {
            return Err(err("Only Alpha in a user session can create routines"));
        }
        let project = (r.trigger.as_deref() == Some("user")).then_some(r.project_root);
        self.save_routine(
            None,
            project,
            serde_json::from_value(input).map_err(err)?,
            "alpha",
            now_ms() / 1000,
        )
    }
    pub fn routine_action(&self, action: Action) -> Result<(), StoreError> {
        let now = now_ms() / 1000;
        let n = match action {
            Action::Save { id, project, spec } => {
                self.save_routine(id, project, spec, "user", now)?;
                1
            }
            Action::Enable { id, enabled } => self.lock_conn()?.execute(
                "UPDATE routines SET enabled=?1,checked=?2,manual=0,revision=revision+1
                 WHERE id=?3 AND (?1=0 OR at IS NULL OR at>?2)",
                params![enabled, now, id],
            )?,
            Action::Skip { id, skip } => {
                let conn = self.lock_conn()?;
                let until = if skip {
                    let (cron, checked) = conn
                        .query_row(
                            "SELECT cron,checked FROM routines WHERE id=? AND enabled=1 AND at IS NULL",
                            [&id],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                        )
                        .optional()?
                        .ok_or_else(|| err("Only a repeating routine that is on can skip a run"))?;
                    let cron = schedule::parse(&cron).map_err(err)?;
                    next_due(&conn, &cron, now.max(checked))?
                        .ok_or_else(|| err("Schedule has no matching date"))?
                } else {
                    now
                };
                conn.execute(
                    "UPDATE routines SET checked=?,revision=revision+1 WHERE id=?",
                    params![until, id],
                )?
            }
            Action::Run { id } => self.lock_conn()?.execute(
                "UPDATE routines SET manual=1,revision=revision+1 WHERE id=? AND manual=0",
                [id],
            )?,
            Action::Delete { id } => self
                .lock_conn()?
                .execute("DELETE FROM routines WHERE id=?", [id])?,
        };
        if n != 1 {
            return Err(err("Routine missing or already queued"));
        }
        Ok(())
    }
    pub fn has_enabled_routines(&self) -> Result<bool, StoreError> {
        Ok(self.lock_conn()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM routines WHERE enabled=1 OR manual=1)",
            [],
            |row| row.get(0),
        )?)
    }

    /// Every routine with its last runs. With a `range` of Unix times, also what was due in it:
    /// `runs` holds what started, failed to start or was missed, and each routine lists the times
    /// that are still `planned`. `skipped` holds every time ahead that the user left out.
    pub fn routines(&self, range: Option<(i64, i64)>) -> Result<Value, StoreError> {
        if range.is_some_and(|(from, to)| to < from || to.saturating_sub(from) > MAX_RANGE) {
            return Err(err("Ask for at most two months at a time"));
        }
        let now = now_ms() / 1000;
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT id,name,bot,project,cron,prompt,author,enabled,manual,at,checked FROM routines ORDER BY name")?;
        let mut history = conn.prepare(&format!(
            "{RUNS} WHERE h.routine=?1 AND h.error IS NOT ?2 ORDER BY h.id DESC LIMIT 10"
        ))?;
        let mut list = vec![];
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let cron: String = r.get(4)?;
            let enabled: bool = r.get(7)?;
            let at: Option<i64> = r.get(9)?;
            // A skipped run counts as checked before it is due.
            let checked: i64 = r.get(10)?;
            let spec = schedule::parse(&cron).map_err(err)?;
            let next = match at {
                _ if !enabled => None,
                Some(at) => Some(at),
                None => next_due(&conn, &spec, now.max(checked))?,
            };
            let often = match (at, next) {
                (None, Some(t)) => {
                    let day =
                        occurrences(&conn, &spec, t - 60, t + 86_340, false, OFTEN_PER_DAY + 1)?;
                    day.len() > OFTEN_PER_DAY
                }
                _ => false,
            };
            let mut planned = vec![];
            if let (Some((from, to)), true, false) = (range, enabled, often) {
                if let Some(at) = at {
                    planned.extend((from..to).contains(&at).then_some(at));
                } else {
                    let all = MAX_RANGE as usize / 86_400 * OFTEN_PER_DAY;
                    planned = occurrences(&conn, &spec, checked.max(from - 1), to - 1, false, all)?;
                }
            }
            // Whatever the range, so that the user can always take a skip back.
            let skipped = if enabled && at.is_none() {
                occurrences(&conn, &spec, now, checked, false, MAX_MISSED)?
            } else {
                vec![]
            };
            let events = history
                .query_map([id.as_str(), MISSED], run_json)?
                .collect::<Result<Vec<_>, _>>()?;
            list.push(json!({"id":id,"name":r.get::<_,String>(1)?,"bot":r.get::<_,String>(2)?,"project":r.get::<_,Option<String>>(3)?.map(|p| without_verbatim_prefix(&p)),"cron":cron,"at":at,"prompt":r.get::<_,String>(5)?,"author":r.get::<_,String>(6)?,"enabled":enabled,"queued":r.get::<_,bool>(8)?,"next":next,"often":often,"planned":planned,"skipped":skipped,"history":events}));
        }
        let mut runs = vec![];
        if let Some((from, to)) = range {
            runs = conn
                .prepare(&format!(
                    "{RUNS} WHERE h.due>=? AND h.due<? ORDER BY h.due,h.id"
                ))?
                .query_map([from, to], run_json)?
                .collect::<Result<Vec<_>, _>>()?;
        }
        Ok(json!({"routines":list,"runs":runs}))
    }
    pub(crate) fn dispatch_routines(
        &self,
        now: i64,
        mut start: impl FnMut(&Job) -> Result<String, String>,
    ) -> Result<usize, StoreError> {
        let jobs = {
            let conn = self.lock_conn()?;
            let mut stmt=conn.prepare("SELECT id,bot,project,prompt,revision,checked,manual,cron,at FROM routines WHERE manual=1 OR (enabled=1 AND checked<?)")?;
            let rows = stmt.query_map([now - now.rem_euclid(60)], |r| {
                Ok(Job {
                    id: r.get(0)?,
                    bot: r.get(1)?,
                    project: r
                        .get::<_, Option<String>>(2)?
                        .map(|path| plain_path(PathBuf::from(path))),
                    prompt: r.get(3)?,
                    revision: r.get(4)?,
                    checked: r.get(5)?,
                    manual: r.get(6)?,
                    cron: r.get(7)?,
                    at: r.get(8)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut count = 0;
        for job in jobs {
            let (due, event) = {
                let mut conn = self.lock_conn()?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                // After a pause only the latest due time starts; the ones before it were missed.
                let mut found = if job.manual {
                    vec![now]
                } else if let Some(at) = job.at {
                    Vec::from_iter((at <= now).then_some(at))
                } else {
                    let cron = schedule::parse(&job.cron).map_err(err)?;
                    occurrences(&tx, &cron, job.checked, now, true, MAX_MISSED + 1)?
                }
                .into_iter();
                let due = found.next();
                if due.is_some()&&tx.query_row("SELECT EXISTS(SELECT 1 FROM routine_history h JOIN runs r ON h.run_id=r.id WHERE h.routine=? AND r.status IN ('queued','running','verifying','reviewing','waiting'))",[&job.id],|r|r.get::<_,bool>(0))?{continue}
                if tx.execute("UPDATE routines SET checked=MAX(checked,?1),manual=0,revision=revision+1 WHERE id=?2 AND revision=?3",params![now,job.id,job.revision])?!=1{continue}
                let Some(due) = due else {
                    tx.commit()?;
                    continue;
                };
                // A routine for one time is finished with its first run, also when that was
                // started by hand before the time.
                tx.execute(
                    "UPDATE routines SET enabled=0,at=MIN(at,?) WHERE id=? AND at IS NOT NULL",
                    params![now, job.id],
                )?;
                let mut record = tx.prepare(
                    "INSERT INTO routine_history(routine,due,started,error) VALUES(?,?,?,?)",
                )?;
                for missed in found.rev() {
                    record.execute(params![job.id, missed, now, MISSED])?;
                }
                record.execute(params![job.id, due, now, "Start unconfirmed"])?;
                drop(record);
                let event = tx.last_insert_rowid();
                tx.commit()?;
                (due, event)
            };
            let result = start(&job);
            let (run, error) = match result {
                Ok(id) => {
                    count += 1;
                    (Some(id), None)
                }
                Err(e) => (None, Some(e)),
            };
            self.lock_conn()?.execute(
                "UPDATE routine_history SET run_id=?,error=? WHERE id=? AND routine=? AND due=?",
                params![run, error, event, job.id, due],
            )?;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_schedule_coalesces_and_never_replays() {
        let db = SqliteStore::open_in_memory().unwrap();
        let start = 1_800_000_000;
        let spec = Spec {
            name: "Example".into(),
            bot: "hunter".into(),
            cron: Some("* * * * *".into()),
            at: None,
            prompt: "Report".into(),
        };
        let id = db.save_routine(None, None, spec, "user", start).unwrap();
        assert_eq!(
            db.dispatch_routines(start + 4000, |_| Ok("first".into()))
                .unwrap(),
            1
        );
        assert_eq!(db.dispatch_routines(start + 4001, |_| panic!()).unwrap(), 0);
        let records = db.routines(None).unwrap();
        let events = &records["routines"][0]["history"];
        assert_eq!(events.as_array().unwrap().len(), 1);
        assert_eq!(events[0]["due"], start + 3960);
        db.routine_action(Action::Enable {
            id: id.clone(),
            enabled: false,
        })
        .unwrap();
        assert_eq!(db.dispatch_routines(start + 9000, |_| panic!()).unwrap(), 0);
        db.routine_action(Action::Run { id: id.clone() }).unwrap();
        db.dispatch_routines(start + 9100, |_| Err("unavailable".into()))
            .unwrap();
        assert_eq!(
            db.routines(None).unwrap()["routines"][0]["history"][0]["error"],
            "unavailable"
        );
        db.routine_action(Action::Delete { id }).unwrap();
        assert_eq!(db.routines(None).unwrap()["routines"], json!([]));
    }
    #[test]
    fn a_project_saved_in_the_form_of_canonicalize_is_given_as_users_write_it() {
        let db = SqliteStore::open_in_memory().unwrap();
        let start = 1_800_000_000;
        let spec = Spec {
            name: "Example".into(),
            bot: "hunter".into(),
            cron: Some("* * * * *".into()),
            at: None,
            prompt: "Report".into(),
        };
        db.save_routine(None, None, spec, "user", start).unwrap();
        db.lock_conn()
            .unwrap()
            .execute(r"UPDATE routines SET project='\\?\C:\work'", [])
            .unwrap();
        assert_eq!(
            db.routines(None).unwrap()["routines"][0]["project"],
            r"C:\work"
        );
        let mut project = None;
        db.dispatch_routines(start + 4000, |job| {
            project.clone_from(&job.project);
            Ok("run".into())
        })
        .unwrap();
        assert_eq!(project, Some(PathBuf::from(r"C:\work")));
    }
    #[test]
    fn daily_trigger_matches_system_local_minute() {
        let db = SqliteStore::open_in_memory().unwrap();
        let c = db.lock_conn().unwrap();
        let t = next_due(&c, &schedule::parse("20 9 * * *").unwrap(), 1800000000)
            .unwrap()
            .unwrap();
        let display: String = c
            .query_row(
                "SELECT strftime('%H:%M',?,'unixepoch','localtime')",
                [t],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(display, "09:20");
    }

    const DAY: i64 = 86_400;

    fn spec(cron: Option<&str>, at: Option<&str>) -> Spec {
        Spec {
            name: "Example".into(),
            bot: "hunter".into(),
            cron: cron.map(Into::into),
            at: at.map(Into::into),
            prompt: "Report".into(),
        }
    }
    fn minute_text(db: &SqliteStore, t: i64) -> String {
        db.lock_conn()
            .unwrap()
            .query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M',?,'unixepoch','localtime')",
                [t],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn this_minute() -> i64 {
        let now = now_ms() / 1000;
        now - now.rem_euclid(60)
    }
    /// `GET /api/routines` for the given times: the only routine and the runs.
    fn look(db: &SqliteStore, from: i64, to: i64) -> (Value, Vec<Value>) {
        let mut all = db.routines(Some((from, to))).unwrap();
        let runs = all["runs"].as_array().unwrap().clone();
        (all["routines"][0].take(), runs)
    }

    #[test]
    fn a_one_time_routine_starts_once_and_is_finished() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        let at = now + 2 * DAY;
        let text = minute_text(&db, at);
        let id = db
            .save_routine(None, None, spec(None, Some(&text)), "user", now)
            .unwrap();
        let (routine, runs) = look(&db, now, at + DAY);
        assert_eq!(routine["at"], at);
        assert_eq!(routine["next"], at);
        assert_eq!(routine["planned"], json!([at]));
        assert!(runs.is_empty());

        assert_eq!(db.dispatch_routines(at - 30, |_| panic!()).unwrap(), 0);
        // The computer slept through the time, so the run starts late.
        let late = at + 5 * 3600;
        assert_eq!(db.dispatch_routines(late, |_| Ok("run".into())).unwrap(), 1);
        let (routine, runs) = look(&db, now, at + DAY);
        assert_eq!(routine["enabled"], false);
        assert_eq!(routine["planned"], json!([]));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["due"], at);
        assert_eq!(runs[0]["started"], late);
        // Neither the next day nor the same date a year later starts it again.
        for later in [DAY, 366 * DAY] {
            assert_eq!(db.dispatch_routines(late + later, |_| panic!()).unwrap(), 0);
        }
        // A run that failed to start does not repeat on its own, but the user can start it.
        db.routine_action(Action::Run { id: id.clone() }).unwrap();
        db.dispatch_routines(late + 60, |_| Err("unavailable".into()))
            .unwrap();
        assert_eq!(db.dispatch_routines(late + 120, |_| panic!()).unwrap(), 0);
        // A new time makes it wait again.
        let text = minute_text(&db, at + 9 * DAY);
        db.save_routine(Some(id), None, spec(None, Some(&text)), "user", late + 180)
            .unwrap();
        let (routine, _) = look(&db, now, now);
        assert_eq!(routine["enabled"], true);
        assert_eq!(routine["next"], at + 9 * DAY);
    }

    #[test]
    fn a_one_time_routine_started_by_hand_does_not_run_again_at_its_time() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        let text = minute_text(&db, now + DAY);
        let id = db
            .save_routine(None, None, spec(None, Some(&text)), "user", now)
            .unwrap();
        db.routine_action(Action::Run { id: id.clone() }).unwrap();
        assert_eq!(db.dispatch_routines(now, |_| Ok("run".into())).unwrap(), 1);
        assert_eq!(db.dispatch_routines(now + DAY, |_| panic!()).unwrap(), 0);
        let again = db.routine_action(Action::Enable { id, enabled: true });
        assert!(again.is_err(), "a finished routine needs a new time");
    }

    #[test]
    fn a_routine_takes_one_valid_time_or_one_schedule() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        let past = minute_text(&db, now - 60);
        let ahead = minute_text(&db, now + 60);
        for (cron, at) in [
            (None, None),
            (Some("0 9 * * *"), Some(ahead.as_str())),
            (None, Some(past.as_str())),
            (None, Some("now")),
            (None, Some("2999-02-30T09:00")),
            (None, Some("2999-01-31 09:00")),
        ] {
            let saved = db.save_routine(None, None, spec(cron, at), "user", now);
            assert!(saved.is_err(), "{cron:?} {at:?}");
        }
        db.save_routine(None, None, spec(None, Some(&ahead)), "user", now)
            .unwrap();
    }

    #[test]
    fn runs_that_did_not_start_are_on_record_and_only_the_latest_starts() {
        let db = SqliteStore::open_in_memory().unwrap();
        let start = this_minute() - 10 * DAY;
        db.save_routine(None, None, spec(Some("0 2 * * *"), None), "user", start)
            .unwrap();
        let wake = start + 3 * DAY + 60;
        assert_eq!(db.dispatch_routines(wake, |_| Ok("run".into())).unwrap(), 1);
        let (routine, runs) = look(&db, start, wake);
        let missed: Vec<_> = runs.iter().map(|r| r["missed"] == true).collect();
        assert_eq!(missed, [true, true, false]);
        assert!(runs
            .windows(2)
            .all(|w| w[0]["due"].as_i64() < w[1]["due"].as_i64()));
        assert_eq!(routine["history"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_skipped_run_does_not_start_and_can_be_taken_back() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        let id = db
            .save_routine(None, None, spec(Some("0 2 * * *"), None), "user", now)
            .unwrap();
        let skip = |skip| {
            let id = id.clone();
            db.routine_action(Action::Skip { id, skip }).unwrap();
            look(&db, now, now + 5 * DAY).0
        };
        let first = look(&db, now, now).0["next"].as_i64().unwrap();
        let routine = skip(true);
        assert_eq!(routine["skipped"], json!([first]));
        let second = routine["next"].as_i64().unwrap();
        assert!(second > first);
        assert_eq!(routine["planned"][0], second);
        let far = look(&db, now - 9 * DAY, now - 8 * DAY).0;
        assert_eq!(far["skipped"], json!([first]), "in any week on screen");
        assert_eq!(skip(false)["next"], first);

        skip(true);
        // Starting it by hand meanwhile does not bring the skipped run back.
        db.routine_action(Action::Run { id: id.clone() }).unwrap();
        db.dispatch_routines(now, |_| Ok("by hand".into())).unwrap();
        assert_eq!(db.dispatch_routines(first + 60, |_| panic!()).unwrap(), 0);
        assert_eq!(
            db.dispatch_routines(second, |_| Ok("run".into())).unwrap(),
            1
        );
        let (_, runs) = look(&db, now - 60, second + 60);
        assert!(runs.iter().all(|r| r["missed"] == false), "{runs:?}");
    }

    #[test]
    fn a_new_text_keeps_the_schedule_and_a_new_time_restarts_it() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        let save = |id, cron| db.save_routine(id, None, spec(Some(cron), None), "user", now);
        let id = save(None, "0 2 * * *").unwrap();
        db.routine_action(Action::Skip {
            id: id.clone(),
            skip: true,
        })
        .unwrap();
        let skipped = |db: &SqliteStore| look(db, now, now + 3 * DAY).0["skipped"].clone();
        save(Some(id.clone()), "0 2 * * *").unwrap();
        assert_eq!(skipped(&db).as_array().unwrap().len(), 1);
        save(Some(id), "0 3 * * *").unwrap();
        assert_eq!(skipped(&db), json!([]));
    }

    #[test]
    fn a_frequent_routine_has_no_list_of_planned_times() {
        let db = SqliteStore::open_in_memory().unwrap();
        let now = this_minute();
        for (cron, often) in [("*/30 * * * *", true), ("0 */6 * * *", false)] {
            db.lock_conn()
                .unwrap()
                .execute("DELETE FROM routines", [])
                .unwrap();
            db.save_routine(None, None, spec(Some(cron), None), "user", now)
                .unwrap();
            let (routine, _) = look(&db, now, now + 7 * DAY);
            assert_eq!(routine["often"], often);
            assert_eq!(routine["planned"].as_array().unwrap().is_empty(), often);
        }
        assert!(db.routines(Some((0, now))).is_err());
    }
}
