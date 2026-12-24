//! User and Alpha routines. The project schedules.toml interface retains its UTC semantics.
use super::*;
use crate::cli_settings::{plain_path, without_verbatim_prefix};
use crate::schedule::{self, CronSpec};
use serde_json::{json, Value};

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
    cron: String,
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
}

pub fn schema(key: &str) -> Value {
    json!({"name":"create_routine","description":"Alpha only. Create a recurring task only on explicit user request. Uses the current project (none for a direct chat), system local time, five-field cron and the chosen bot's default route.",
 (key):{"type":"object","properties":{"name":{"type":"string"},"bot":{"type":"string","description":"Exact bot ID"},"cron":{"type":"string","description":"minute hour day month weekday"},"prompt":{"type":"string"}},"required":["name","bot","cron","prompt"]}})
}

// Compare local calendar minutes. SQLite uses the OS time zone on all desktop targets.
fn local(conn: &Connection, t: i64) -> Result<i64, StoreError> {
    Ok(
        conn.query_row("SELECT unixepoch(?,'unixepoch','localtime')", [t], |r| {
            r.get(0)
        })?,
    )
}
fn occurrence(
    conn: &Connection,
    spec: &CronSpec,
    now: i64,
    after: Option<i64>,
) -> Result<Option<i64>, StoreError> {
    let minute = now - now.rem_euclid(60);
    if after.is_some_and(|t| t >= minute) {
        return Ok(None);
    }
    let backwards = after.is_some();
    let mut cursor = if backwards { minute } else { minute + 60 };
    // Evaluate each local wall-clock minute only once on a fall-back transition.
    let mut offset = local(conn, cursor)? - cursor;
    let mut changing = true;
    for _ in 0..(8 * 366 * 24 * 60) {
        if after.is_some_and(|last| cursor <= last) {
            break;
        }
        if cursor.rem_euclid(3600) == if backwards { 3540 } else { 0 } {
            let end = cursor + if backwards { -3540 } else { 3540 };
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
                return Ok(Some(cursor));
            }
        }
        cursor += if backwards { -60 } else { 60 };
    }
    Ok(None)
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
        let cron = spec.cron.trim();
        if name.is_empty()
            || name.chars().count() > 80
            || prompt.is_empty()
            || prompt.chars().count() > 6000
            || cron.len() > 120
        {
            return Err(err(
                "Use a name up to 80 characters and a prompt up to 6000 characters",
            ));
        }
        let parsed = schedule::parse(cron).map_err(err)?;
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
            bot.check_project(root)?
        }
        let project = project.map(|p| plain_path(p).to_string_lossy().into_owned());
        let conn = self.lock_conn()?;
        if occurrence(&conn, &parsed, now, None)?.is_none() {
            return Err(err("Schedule has no matching date"));
        }
        if let Some(id) = id {
            let n=conn.execute("UPDATE routines SET name=?,bot=?,project=?,cron=?,prompt=?,checked=?,manual=0,revision=revision+1 WHERE id=?",params![name,spec.bot,project,cron,prompt,now,id])?;
            if n != 1 {
                return Err(err("Routine not found"));
            }
            Ok(id)
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            conn.execute("INSERT INTO routines(id,name,bot,project,cron,prompt,author,checked) VALUES(?,?,?,?,?,?,?,?)",params![id,name,spec.bot,project,cron,prompt,author,now])?;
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
                "UPDATE routines SET enabled=?,checked=?,manual=0,revision=revision+1 WHERE id=?",
                params![enabled, now, id],
            )?,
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

    pub fn routines(&self) -> Result<Value, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT id,name,bot,project,cron,prompt,author,enabled,manual FROM routines ORDER BY name")?;
        let mut history=conn.prepare("SELECT h.due,h.started,h.run_id,h.error,r.status,r.error FROM routine_history h LEFT JOIN runs r ON r.id=h.run_id WHERE h.routine=? ORDER BY h.id DESC LIMIT 10")?;
        let mut list = vec![];
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let cron: String = r.get(4)?;
            let enabled: bool = r.get(7)?;
            let next = if enabled {
                occurrence(
                    &conn,
                    &schedule::parse(&cron).map_err(err)?,
                    now_ms() / 1000,
                    None,
                )?
            } else {
                None
            };
            let events=history.query_map([&id],|h|Ok(json!({"due":h.get::<_,i64>(0)?,"started":h.get::<_,i64>(1)?,"run_id":h.get::<_,Option<String>>(2)?,"error":h.get::<_,Option<String>>(3)?.or(h.get(5)?),"status":h.get::<_,Option<String>>(4)?})))?.collect::<Result<Vec<_>,_>>()?;
            list.push(json!({"id":id,"name":r.get::<_,String>(1)?,"bot":r.get::<_,String>(2)?,"project":r.get::<_,Option<String>>(3)?.map(|p| without_verbatim_prefix(&p)),"cron":cron,"prompt":r.get::<_,String>(5)?,"author":r.get::<_,String>(6)?,"enabled":enabled,"queued":r.get::<_,bool>(8)?,"next":next,"history":events}));
        }
        Ok(json!({"routines":list}))
    }
    pub(crate) fn dispatch_routines(
        &self,
        now: i64,
        mut start: impl FnMut(&Job) -> Result<String, String>,
    ) -> Result<usize, StoreError> {
        let jobs = {
            let conn = self.lock_conn()?;
            let mut stmt=conn.prepare("SELECT id,bot,project,prompt,revision,checked,manual,cron FROM routines WHERE manual=1 OR (enabled=1 AND checked<?)")?;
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
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut count = 0;
        for job in jobs {
            let (due, event) = {
                let mut conn = self.lock_conn()?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let due = if job.manual {
                    Some(now)
                } else {
                    occurrence(
                        &tx,
                        &schedule::parse(&job.cron).map_err(err)?,
                        now,
                        Some(job.checked),
                    )?
                };
                if due.is_some()&&tx.query_row("SELECT EXISTS(SELECT 1 FROM routine_history h JOIN runs r ON h.run_id=r.id WHERE h.routine=? AND r.status IN ('queued','running','verifying','reviewing'))",[&job.id],|r|r.get::<_,bool>(0))?{continue}
                if tx.execute("UPDATE routines SET checked=?,manual=0,revision=revision+1 WHERE id=? AND revision=?",params![now,job.id,job.revision])?!=1{continue}
                let Some(due) = due else {
                    tx.commit()?;
                    continue;
                };
                tx.execute("INSERT INTO routine_history(routine,due,started,error) VALUES(?,?,?,'Start unconfirmed')",params![job.id,due,now])?;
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
            cron: "* * * * *".into(),
            prompt: "Report".into(),
        };
        let id = db.save_routine(None, None, spec, "user", start).unwrap();
        assert_eq!(
            db.dispatch_routines(start + 4000, |_| Ok("first".into()))
                .unwrap(),
            1
        );
        assert_eq!(db.dispatch_routines(start + 4001, |_| panic!()).unwrap(), 0);
        let records = db.routines().unwrap();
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
            db.routines().unwrap()["routines"][0]["history"][0]["error"],
            "unavailable"
        );
        db.routine_action(Action::Delete { id }).unwrap();
        assert_eq!(db.routines().unwrap()["routines"], json!([]));
    }
    #[test]
    fn a_project_saved_in_the_form_of_canonicalize_is_given_as_users_write_it() {
        let db = SqliteStore::open_in_memory().unwrap();
        let start = 1_800_000_000;
        let spec = Spec {
            name: "Example".into(),
            bot: "hunter".into(),
            cron: "* * * * *".into(),
            prompt: "Report".into(),
        };
        db.save_routine(None, None, spec, "user", start).unwrap();
        db.lock_conn()
            .unwrap()
            .execute(r"UPDATE routines SET project='\\?\C:\work'", [])
            .unwrap();
        assert_eq!(db.routines().unwrap()["routines"][0]["project"], r"C:\work");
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
        let t = occurrence(
            &c,
            &schedule::parse("20 9 * * *").unwrap(),
            1800000000,
            None,
        )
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
}
