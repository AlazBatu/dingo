//! Decisions an agent took without saying so, and how they still reach the user.
//!
//! An agent can record one itself with `note_assumption`, but forgets it more often than not. So
//! the Watchdog names those of the work it reviews, and Dingo asks a lead that changed files and
//! recorded nothing. Both answer in lines of text ([`FORM`]), because every CLI and every model
//! can write those.
use super::*;
use crate::features::{Features, ASSUMPTIONS};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// What belongs on the list. Every agent reads the same words.
const WHICH: &str = "It counts only if the user could want it differently: behaviour, scope, a text people see, something left out, data, cost. Names of variables and the order of functions do not count. At most three.\n\
Good: \"Deleted notes are gone at once, there is no bin.\" \"The export leaves out archived projects.\"\n\
Bad: \"The helper is called parse_rows.\" \"The size is checked before the name.\"";

const FORM: &str = "DECIDED: what was decided, in one sentence | WHY: one sentence | INSTEAD: the one other way, as a short instruction\n\
Keep the three words in capitals as they are, and write the rest in the user's language. Leave INSTEAD out when there is no single other way.";

const MOST: usize = 3;
const MAX_TEXT: usize = 240;
const MAX_INSTEAD: usize = 80;

/// One decision, as the user reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Decided {
    decided: String,
    because: String,
    instead: String,
}

/// Whose decision it was, when it was not the session's own that has it on its list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Work {
    /// The subagent that decided. `None` when the session did the work itself, or nobody knows.
    by: Option<String>,
    /// At most [`MOST`] decisions count to one piece of work, however often it is reviewed.
    key: String,
    since: i64,
}

/// What an agent is told at the start of a turn, so that nobody has to ask it.
pub(super) fn hint() -> String {
    format!("When you decide something the user might have wanted differently, record it with note_assumption. {WHICH}")
}

fn form_line() -> &'static Regex {
    static LINE: OnceLock<Regex> = OnceLock::new();
    LINE.get_or_init(|| {
        Regex::new(r"(?i)^[\s>*_`#\-•]*(?:\d+[.)]\s*)?[*_`]*decided[*_`]*\s*[:：][*_`]*\s*(.*)$")
            .expect("valid pattern")
    })
}

fn is_nothing(text: &str) -> bool {
    let text = text.trim_matches(|c: char| !c.is_alphanumeric());
    text.is_empty() || ["none", "nothing", "n/a"].contains(&text.to_lowercase().as_str())
}

fn clip(text: &str, max: usize) -> String {
    let text = text.replace('\0', "");
    let text = text.trim().trim_matches(['*', '_', '`']).trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max - 1).collect();
    format!("{}…", kept.trim_end())
}

impl Decided {
    fn new(decided: &str, because: &str, instead: &str) -> Option<Self> {
        // The user sends this with one press, so half of it would be a wrong instruction.
        let instead = clip(instead, usize::MAX);
        let is_short = instead.chars().count() <= MAX_INSTEAD && !is_nothing(&instead);
        (!is_nothing(decided)).then(|| Self {
            decided: clip(decided, MAX_TEXT),
            because: clip(because, MAX_TEXT),
            instead: if is_short { instead } else { String::new() },
        })
    }

    fn read_line(line: &str) -> Option<Self> {
        let rest = form_line().captures(line)?.get(1)?.as_str();
        let mut parts = rest.split('|');
        let decided = parts.next().unwrap_or_default().to_owned();
        let (mut because, mut instead) = ("", "");
        for part in parts {
            let Some((name, text)) = part.split_once([':', '：']) else {
                continue;
            };
            match name.trim_matches(|c: char| !c.is_alphabetic()) {
                name if name.eq_ignore_ascii_case("why") => because = text,
                name if name.eq_ignore_ascii_case("instead") => instead = text,
                _ => {}
            }
        }
        Self::new(&decided, because, instead)
    }

    /// The same in the `decisions` of a verdict that came as JSON.
    fn read_json(value: &Value) -> Option<Self> {
        if let Some(text) = value.as_str() {
            return Self::read_line(text).or_else(|| Self::new(text, "", ""));
        }
        let text = |key: &str| value[key].as_str().unwrap_or_default();
        let because = [text("because"), text("why")].concat();
        Self::new(text("decided"), &because, text("instead"))
    }

    /// Everything `answer` names. What cannot be read is left out.
    pub(crate) fn read(answer: &str) -> Vec<Self> {
        let in_json = crate::engine::extract_verdict_json_candidate(answer)
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
            .and_then(|verdict| verdict["decisions"].as_array().cloned())
            .unwrap_or_default();
        let lines = answer.lines().filter_map(Self::read_line);
        lines
            .chain(in_json.iter().filter_map(Self::read_json))
            .collect()
    }

    /// Whether both are the same text, apart from capitals, spaces and punctuation. One other word
    /// can make it the opposite decision, and one listed twice does less harm than one that is lost.
    fn is_like(&self, other: &str) -> bool {
        let words = |text: &str| -> Vec<String> {
            let text = text.to_lowercase();
            let quote = |c: char| "\"'“”‘’*_`".contains(c);
            let mark = |c: char| quote(c) || ".,;:!?".contains(c);
            // What starts a word can belong to it: `.env`, `!archived`.
            let words = text.split_whitespace();
            let words = words.map(|word| word.trim_start_matches(quote).trim_end_matches(mark));
            words.filter(|w| !w.is_empty()).map(str::to_owned).collect()
        };
        words(&self.decided) == words(other)
    }
}

/// Whether two decisions share so many words that they may be the same. Opposites do too, so only
/// the agent that wrote one of them can tell.
fn may_be_same(one: &str, other: &str) -> bool {
    let words = |text: &str| -> BTreeSet<String> {
        let text = text.to_lowercase();
        let words = text.split(|c: char| !c.is_alphanumeric());
        words.filter(|w| !w.is_empty()).map(str::to_owned).collect()
    };
    let (one, other) = (words(one), words(other));
    one.intersection(&other).count() * 10 >= one.union(&other).count() * 6
}

/// What may be the same decision as the entry `id`, newest first.
fn repeats_of(listed: &[(i64, String)], id: i64) -> Vec<&(i64, String)> {
    let Some((_, text)) = listed.iter().find(|(other, _)| *other == id) else {
        return Vec::new();
    };
    let others = listed.iter().filter(|(other, _)| *other != id);
    others.filter(|(_, o)| may_be_same(text, o)).collect()
}

/// `answer` without the lines about decisions, so that they cannot get in the way of a verdict.
pub(crate) fn without_decisions(answer: &str) -> String {
    let lines = answer.lines().filter(|line| !form_line().is_match(line));
    lines.collect::<Vec<_>>().join("\n")
}

/// `text` without the lines that answer Dingo's question, which say nothing to the user.
pub(crate) fn without_answers(text: &str) -> String {
    // A line of a code block or a rule has no letters either, and belongs to the answer.
    let says_none = |line: &str| line.contains(char::is_alphanumeric) && is_nothing(line);
    let lines = text.split_inclusive('\n');
    let lines = lines.filter(|line| !form_line().is_match(line.trim_end()) && !says_none(line));
    lines.collect()
}

fn on_the_list(known: &[(i64, String)]) -> String {
    if known.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = known.iter().map(|(_, text)| format!("- {text}")).collect();
    format!(
        "\nAlready on the list, so do not repeat it:\n{}",
        lines.join("\n")
    )
}

impl SqliteStore {
    /// The session at the top: the one the user talks to.
    fn lead_of(&self, run_id: &str) -> Result<String, StoreError> {
        let conn = self.lock_conn()?;
        // `UNION` ends a damaged record that is its own ancestor.
        let lead = conn
            .query_row(
                "WITH RECURSIVE up(id, parent) AS (
                   SELECT id, parent_run_id FROM runs WHERE id = ?1
                   UNION SELECT r.id, r.parent_run_id FROM runs r JOIN up ON r.id = up.parent)
                 SELECT id FROM up WHERE parent IS NULL OR parent NOT IN (SELECT id FROM runs)",
                [run_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(lead.unwrap_or_else(|| run_id.to_owned()))
    }

    /// What the session of `run_id` and its subagents have on the list, newest first. What the
    /// user corrected is not settled for good: an agent may decide the same again.
    fn listed(conn: &Connection, lead: &str) -> Result<Vec<(i64, String)>, StoreError> {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE s(id) AS (
               SELECT ?1 UNION SELECT r.id FROM runs r JOIN s ON r.parent_run_id = s.id)
             SELECT id, body FROM decisions
             WHERE run_id IN (SELECT id FROM s) AND kind = 'assumption' AND status <> 'answered'
             ORDER BY id DESC LIMIT 200",
        )?;
        let rows = stmt.query_map([lead], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        let mut listed = Vec::new();
        for row in rows {
            let (id, body) = row?;
            let body: Value = serde_json::from_str(&body)?;
            listed.push((id, body["decided"].as_str().unwrap_or_default().to_owned()));
        }
        Ok(listed)
    }

    fn known_decisions(&self, run_id: &str) -> Vec<(i64, String)> {
        const SHOWN: usize = 12;
        let known = self.lead_of(run_id).and_then(|lead| {
            let conn = self.lock_conn()?;
            Self::listed(&conn, &lead)
        });
        let mut known = known.unwrap_or_default();
        known.truncate(SHOWN);
        known
    }

    /// The entry that already says what an agent wants to record.
    pub(super) fn same_decision(&self, run_id: &str, decided: &str) -> Option<i64> {
        let new = Decided::new(decided, "", "")?;
        let lead = self.lead_of(run_id).ok()?;
        let conn = self.lock_conn().ok()?;
        let known = Self::listed(&conn, &lead).ok()?;
        let same = known.into_iter().find(|(_, text)| new.is_like(text));
        same.map(|(id, _)| id)
    }

    /// What an agent hears when its new entry `id` may repeat another. The entry is on the list
    /// already, so nothing is lost when the agent does not react.
    pub(super) fn repeat_notice(&self, run_id: &str, id: i64) -> Option<String> {
        const SHOWN: usize = 3;
        let lead = self.lead_of(run_id).ok()?;
        let listed = Self::listed(&*self.lock_conn().ok()?, &lead).ok()?;
        let repeats = repeats_of(&listed, id).into_iter().take(SHOWN);
        let lines: Vec<String> = repeats.map(|(id, text)| format!("#{id}: {text}")).collect();
        (!lines.is_empty()).then(|| {
            format!(
                "The list already has something similar:\n{}\nIf that is the same decision in other words, take yours back: call note_assumption with only {{\"take_back\":{id}}}. If yours is a different decision, leave it and continue.",
                lines.join("\n")
            )
        })
    }

    /// Deletes an entry that an agent calls a repeat. It has to be the agent's own, the user must
    /// not have reacted to it, and what it repeats must still be on the list.
    pub(super) fn take_back_decision(&self, run_id: &str, id: i64) -> Result<(), StoreError> {
        let lead = self.lead_of(run_id)?;
        let mut conn = self.lock_conn()?;
        // Two agents must not each take back the entry the other one points at.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let is_repeat = !repeats_of(&Self::listed(&tx, &lead)?, id).is_empty();
        let deleted = is_repeat
            && tx.execute(
                "DELETE FROM decisions WHERE id=?1 AND run_id=?2 AND kind='assumption' AND status='assumed'
                 AND json_extract(body,'$.found_by') IS NULL",
                params![id, run_id],
            )? == 1;
        if !deleted {
            return Err(StoreError::InvalidData(format!(
                "#{id} stays on the list. You can take back only an entry of your own that the user has not reacted to and that repeats another one"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn has_decided_since(&self, run_id: &str, since: i64) -> Result<bool, StoreError> {
        Ok(self.lock_conn()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM decisions WHERE run_id=?1 AND kind='assumption' AND created_ms>=?2)",
            params![run_id, since],
            |r| r.get(0),
        )?)
    }

    /// Whether the user has written to a working agent since the event `seq`.
    pub(crate) fn user_wrote_after(&self, run_id: &str, seq: i64) -> bool {
        self.lock_conn().is_ok_and(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND role='user' AND seq>?2)",
                params![run_id, seq],
                |r| r.get(0),
            )
            .unwrap_or(false)
        })
    }

    /// What the Watchdog is told in addition to its review.
    pub(crate) fn ask_the_watchdog(&self, run_id: &str) -> String {
        format!(
            "Also name what the agent decided without being told: things the task left open, that its own words do not mention. {WHICH}\n\
             Write each on a line of its own before your verdict:\n{FORM}\n\
             Write no such line when there is nothing. These lines are for the user. They are no reason to approve or to reject.{}",
            on_the_list(&self.known_decisions(run_id))
        )
    }

    /// The question to a lead that changed files and recorded nothing.
    pub(crate) fn ask_the_lead(&self, run_id: &str) -> String {
        format!(
            "[Dingo asks this. The user sees neither the question nor your answer.]\n\
             This turn changed files, and you recorded no decision. Did you decide something that the user did not settle and that you have not recorded? {WHICH}\n\
             Answer with one line for each and nothing else:\n{FORM}\n\
             Answer NONE when there was nothing. Use no tool and go on with nothing.{}",
            on_the_list(&self.known_decisions(run_id))
        )
    }

    /// Records what a lead answered. Returns how many are new.
    pub(crate) fn record_own_decisions(
        &self,
        run_id: &str,
        answer: &str,
        now: i64,
    ) -> Result<usize, StoreError> {
        self.record_decided(run_id, None, Decided::read(answer), now)
    }

    /// Records what the Watchdog found in the work of `author`, on the list of the session that
    /// leads. Returns how many are new.
    pub(crate) fn record_found_decisions(
        &self,
        author: &str,
        answer: &str,
        now: i64,
    ) -> Result<usize, StoreError> {
        let work = Some(self.work_of(author)?);
        self.record_decided(&self.lead_of(author)?, work, Decided::read(answer), now)
    }

    /// The same for a Watchdog with a session of its own, which was told in words what to read.
    pub(crate) fn record_decisions_of_watchdog(
        &self,
        watchdog: &str,
        answer: &str,
        now: i64,
    ) -> Result<usize, StoreError> {
        let found = Decided::read(answer);
        if found.is_empty() {
            return Ok(0);
        }
        let lead = self.lead_of(watchdog)?;
        let work = match self.reviewed_by(watchdog, &lead)? {
            Some(author) => self.work_of(&author)?,
            None => {
                // Several Watchdogs of one workflow read the same work.
                let workflow = self.find_workflow_run_for_session(watchdog)?;
                Work {
                    by: None,
                    key: workflow.map_or_else(|| watchdog.to_owned(), |flow| flow.id),
                    since: 0,
                }
            }
        };
        self.record_decided(&lead, Some(work), found, now)
    }

    /// Whose work a Watchdog read: the agent whose session or branch its task names, else the only
    /// one there is.
    fn reviewed_by(&self, watchdog: &str, lead: &str) -> Result<Option<String>, StoreError> {
        let Some(run) = self.get_run(watchdog)? else {
            return Ok(None);
        };
        let mut family = vec![lead.to_owned()];
        let mut at = 0;
        while at < family.len() {
            let children = self.list_children(&family[at])?;
            let new = children.into_iter().map(|child| child.id);
            let new: Vec<String> = new.filter(|id| !family.contains(id)).collect();
            family.extend(new);
            at += 1;
        }
        let mut authors = Vec::new();
        for id in family.into_iter().filter(|id| id != lead && id != watchdog) {
            let role = self.get_run(&id)?.map(|run| run.role_name);
            let role = role.map(|role| crate::role_id_for_name(&role));
            if role.is_some_and(|r| r != "watchdog" && !crate::engine::is_direct_role(&r)) {
                authors.push(id);
            }
        }
        let is_named = |id: &&String| id.get(..8).is_some_and(|short| run.prompt.contains(short));
        let mut named = authors.iter().filter(is_named);
        if let (Some(one), None) = (named.next(), named.next()) {
            return Ok(Some(one.clone()));
        }
        let before = run.parent_run_id.filter(|id| authors.contains(id));
        Ok(before.or_else(|| authors.is_empty().then(|| lead.to_owned())))
    }

    fn work_of(&self, author: &str) -> Result<Work, StoreError> {
        let run = self
            .get_run(author)?
            .ok_or_else(|| StoreError::RunNotFound(author.to_owned()))?;
        // What it is told later is another piece of work.
        let since: Option<i64> = self.lock_conn()?.query_row(
            "SELECT MAX(created_at_ms) FROM events WHERE run_id=?1 AND role='user'",
            [author],
            |r| r.get(0),
        )?;
        Ok(Work {
            by: (run.parent_run_id.is_some()).then(|| crate::role_display_name(&run.role_name)),
            key: author.to_owned(),
            since: since.unwrap_or(0),
        })
    }

    fn record_decided(
        &self,
        lead: &str,
        work: Option<Work>,
        found: Vec<Decided>,
        now: i64,
    ) -> Result<usize, StoreError> {
        if found.is_empty() {
            return Ok(0);
        }
        let run = self
            .get_run(lead)?
            .ok_or_else(|| StoreError::RunNotFound(lead.to_owned()))?;
        let project = canonical_project_key(&run.project_root);
        let mut conn = self.lock_conn()?;
        // Two Watchdogs can end at the same moment.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut known = Self::listed(&tx, lead)?;
        let mut room = MOST;
        if let Some(work) = &work {
            let used: i64 = tx.query_row(
                "SELECT COUNT(*) FROM decisions WHERE run_id=?1 AND kind='assumption' AND created_ms>=?2
                 AND json_extract(body,'$.work')=?3",
                params![lead, work.since, work.key],
                |r| r.get(0),
            )?;
            room = MOST.saturating_sub(used as usize);
        }
        let mut new = 0;
        for one in found {
            if new == room {
                break;
            }
            if known.iter().any(|(_, text)| one.is_like(text)) {
                continue;
            }
            let mut body = json!({"decided": one.decided});
            for (key, text) in [("because", &one.because), ("instead", &one.instead)] {
                if !text.is_empty() {
                    body[key] = json!(text);
                }
            }
            if let Some(work) = &work {
                body["work"] = json!(work.key);
                body["found_by"] = json!("Watchdog");
                if let Some(by) = &work.by {
                    body["by"] = json!(by);
                }
            }
            tx.execute(
                "INSERT INTO decisions(run_id,project,kind,body,status,created_ms) VALUES(?1,?2,'assumption',?3,'assumed',?4)",
                params![lead, project, body.to_string(), now],
            )?;
            known.push((tx.last_insert_rowid(), one.decided));
            new += 1;
        }
        tx.commit()?;
        Ok(new)
    }
}

/// Whether the user wants this list in the project at all.
pub(crate) fn is_wanted(data_dir: &Path, project_root: &Path) -> bool {
    let project = canonical_project_key(project_root);
    Features::load(data_dir).is_ok_and(|f| f.enabled(ASSUMPTIONS, Some(&project)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Alpha `lead`, its Hunter `hunter-1` and its Watchdog `watch-01`.
    fn db() -> SqliteStore {
        let db = SqliteStore::open_in_memory().unwrap();
        add(&db, "lead", "alpha", None, "Build it");
        add(&db, "hunter-1", "hunter", Some("lead"), "Build it");
        add(
            &db,
            "watch-01",
            "watchdog",
            Some("lead"),
            "Review branch dingo/hunter-1",
        );
        db
    }

    fn add(db: &SqliteStore, id: &str, role: &str, parent: Option<&str>, prompt: &str) {
        let mut run = crate::store::tests::sample_run(id, 1);
        run.role_name = role.into();
        run.parent_run_id = parent.map(Into::into);
        run.prompt = prompt.into();
        db.insert_run(&run).unwrap();
    }

    fn listed(db: &SqliteStore, run: &str) -> Vec<Value> {
        let rows = db.run_decisions(run).unwrap();
        rows.into_iter().map(|row| row["body"].clone()).collect()
    }

    fn texts(db: &SqliteStore, run: &str) -> Vec<String> {
        let rows = listed(db, run).into_iter();
        rows.map(|body| body["decided"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn every_way_a_model_writes_the_line_is_read() {
        let one = |line: &str| {
            let mut read = Decided::read(line);
            assert_eq!(read.len(), 1, "{line}");
            let one = read.remove(0);
            (one.decided, one.because, one.instead)
        };
        let whole = (
            "Reports use A4".into(),
            "All others do".into(),
            "Use Letter".into(),
        );
        for line in [
            "DECIDED: Reports use A4 | WHY: All others do | INSTEAD: Use Letter",
            "- **DECIDED:** Reports use A4 | **WHY:** All others do | **INSTEAD:** Use Letter",
            "1. Decided\u{ff1a}Reports use A4|instead: Use Letter|why: All others do",
            "> `DECIDED: Reports use A4 | WHY: All others do | INSTEAD: Use Letter`",
        ] {
            assert_eq!(one(line), whole, "{line}");
        }
        assert_eq!(one("DECIDED: Raporlar A4").0, "Raporlar A4");
        let long = format!(
            "DECIDED: {} | INSTEAD: {}",
            "a".repeat(900),
            "b".repeat(900)
        );
        let (decided, _, instead) = one(&long);
        assert_eq!((decided.chars().count(), instead.as_str()), (MAX_TEXT, ""));
        for nothing in [
            "DECIDED: none",
            "DECIDED:",
            "NONE",
            "I decided: x",
            "",
            "decided x",
        ] {
            assert_eq!(Decided::read(nothing), [], "{nothing}");
        }
        let json = r#"{"verdict":"APPROVE","decisions":["No bin",{"decided":"A4","instead":"Letter"},7,{}]}"#;
        assert_eq!(Decided::read(json).len(), 2);
    }

    #[test]
    fn only_the_answer_to_the_question_is_taken_out() {
        let reply = "It is done.\n\n```\nlet a = 1;\n```\n---\n- None of them is left\n";
        assert_eq!(without_answers(reply), reply);
        let mixed = format!("NONE\n**None.**\n- DECIDED: x | WHY: y\n{reply}");
        assert_eq!(without_answers(&mixed), reply);
    }

    #[test]
    fn what_the_watchdog_finds_is_on_the_list_of_the_session_that_leads() {
        let db = db();
        let answer = "Fine.\nDECIDED: Deleted notes are gone at once | INSTEAD: Keep them for 30 days\nVERDICT: APPROVE";
        assert_eq!(db.record_found_decisions("hunter-1", answer, 5).unwrap(), 1);
        assert_eq!(texts(&db, "hunter-1"), Vec::<String>::new());
        let row = &listed(&db, "lead")[0];
        assert_eq!(
            (&row["by"], &row["found_by"]),
            (&json!("Hunter"), &json!("Watchdog"))
        );
        // A second review, by a Watchdog with a session of its own, adds nothing.
        let again = "DECIDED: deleted notes are gone at once.\nVERDICT: APPROVE";
        assert_eq!(
            db.record_decisions_of_watchdog("watch-01", again, 6)
                .unwrap(),
            0
        );
        // The user corrects it: the one who leads hears whose decision it was.
        let reply = crate::store::decisions::DecisionReply::Answer {
            options: vec![],
            note: "Keep them".into(),
            parts: Default::default(),
        };
        db.reply_decision(1, &reply, 7).unwrap();
        let sent = db.unsent_decisions().unwrap().remove(0);
        assert_eq!(sent.run_id, "lead");
        assert!(sent.body.contains("Hunter decided"), "{}", sent.body);
    }

    #[test]
    fn what_the_agent_recorded_itself_is_not_repeated() {
        let db = db();
        let f = Features::default();
        let note = |run: &str, text: &str| {
            let input = json!({"decided": text});
            db.decision_tool(run, "note_assumption", input, &f, 1)
                .unwrap()
        };
        note("hunter-1", "Reports use A4 paper");
        assert!(db
            .ask_the_watchdog("hunter-1")
            .contains("- Reports use A4 paper"));
        let answer = "DECIDED: Reports use A4 paper.\nDECIDED: The export leaves out old projects";
        assert_eq!(db.record_found_decisions("hunter-1", answer, 2).unwrap(), 1);
        assert_eq!(texts(&db, "lead"), ["The export leaves out old projects"]);
        // Nor does the lead repeat what it read in the answer of the Watchdog.
        assert!(note("lead", "The export leaves out old projects.").contains("Already"));
        assert_eq!(texts(&db, "lead").len(), 1);
    }

    #[test]
    fn a_decision_that_only_looks_like_another_is_not_lost() {
        for (one, other) in [
            (
                "The export includes archived projects",
                "The export excludes archived projects",
            ),
            (
                "Deleted notes are kept for 30 days",
                "Deleted notes are kept for 90 days",
            ),
            (
                "The list shows old projects",
                "The list shows not old projects",
            ),
            ("Anna sees what Ben wrote", "Ben sees what Anna wrote"),
            ("Silinen notlar geri gelir", "Silinen notlar geri gelmez"),
            (
                "The export leaves out .env files",
                "The export leaves out env files",
            ),
            ("The list shows !archived", "The list shows archived"),
        ] {
            let db = db();
            for text in [one, other] {
                let input = json!({ "decided": text });
                db.decision_tool("lead", "note_assumption", input, &Features::default(), 1)
                    .unwrap();
            }
            assert_eq!(texts(&db, "lead").len(), 2, "{other}");
            let answer = format!("DECIDED: {one}\nDECIDED: {other}");
            let found = db.record_found_decisions("hunter-1", &answer, 2);
            assert_eq!(found.unwrap(), 0, "both are on the list");
            add(&db, "alone", "alpha", None, "Fix it");
            assert_eq!(db.record_own_decisions("alone", &answer, 2).unwrap(), 2);
            add(&db, "empty", "alpha", None, "Fix it");
            add(&db, "hunter-2", "hunter", Some("empty"), "Fix it");
            let found = db.record_found_decisions("hunter-2", &answer, 2);
            assert_eq!(found.unwrap(), 2, "{other}");
        }
    }

    #[test]
    fn an_agent_can_take_back_only_its_own_repeat() {
        let db = db();
        let tool = |run: &str, input: Value| {
            db.decision_tool(run, "note_assumption", input, &Features::default(), 1)
        };
        let note = |run: &str, text: &str| tool(run, json!({ "decided": text })).unwrap();
        let take_back = |run: &str, id: i64| tool(run, json!({ "take_back": id }));

        assert_eq!(
            note("lead", "Reports use A4 paper"),
            "Recorded as #1. Continue."
        );
        // Nothing on the list is like it, so nothing would tell the user about it any more.
        assert!(take_back("lead", 1).is_err());
        let told = note("hunter-1", "All reports use A4 paper");
        for part in [
            "Recorded as #2",
            "#1: Reports use A4 paper",
            "{\"take_back\":2}",
        ] {
            assert!(told.contains(part), "{told}");
        }
        assert_eq!(
            texts(&db, "hunter-1").len(),
            1,
            "it is there without an answer"
        );
        assert!(take_back("lead", 2).is_err(), "of another session");
        let both = json!({"decided": "Notes are kept", "take_back": 2});
        assert!(
            tool("hunter-1", both).is_err(),
            "a new decision would be lost"
        );
        take_back("hunter-1", 2).unwrap();
        assert!(texts(&db, "hunter-1").is_empty());
        assert!(take_back("hunter-1", 2).is_err());
        assert!(
            take_back("lead", 1).is_err(),
            "the last one of its kind stays"
        );

        note("lead", "The reports use A4 paper");
        let accept = crate::store::decisions::DecisionReply::Accept;
        db.reply_decision(3, &accept, 2).unwrap();
        assert!(take_back("lead", 3).is_err(), "the user agreed to it");

        db.record_found_decisions("hunter-1", "DECIDED: Reports now use A4 paper", 3)
            .unwrap();
        assert!(take_back("lead", 4).is_err(), "the Watchdog found it");
        assert_eq!(texts(&db, "lead").len(), 3);
    }

    #[test]
    fn one_piece_of_work_adds_at_most_three() {
        let db = db();
        let many = |from: u32| -> String {
            let words = [
                "apples", "bridges", "candles", "doors", "engines", "forests",
            ];
            let picked = words.iter().skip(from as usize).take(4);
            picked.map(|w| format!("DECIDED: {w}\n")).collect()
        };
        assert_eq!(
            db.record_found_decisions("hunter-1", &many(0), 2).unwrap(),
            3
        );
        assert_eq!(
            db.record_decisions_of_watchdog("watch-01", &many(2), 3)
                .unwrap(),
            0
        );
        // A new message is new work.
        let told = AgentEvent::TextDelta {
            text: "Now the doors".into(),
        };
        db.append_event("hunter-1", 1, "user", &told).unwrap();
        let later = now_ms() + 1;
        assert_eq!(
            db.record_found_decisions("hunter-1", &many(3), later)
                .unwrap(),
            3
        );
        assert_eq!(
            db.record_own_decisions(
                "lead",
                "DECIDED: ice\nDECIDED: jam\nDECIDED: kites\nDECIDED: lamps",
                later
            )
            .unwrap(),
            3
        );
    }

    #[test]
    fn nobody_is_named_when_nobody_knows_who_decided() {
        let db = db();
        add(&db, "hunter-2", "hunter", Some("lead"), "Another part");
        add(
            &db,
            "watch-02",
            "watchdog",
            Some("lead"),
            "Review the last commit",
        );
        db.record_decisions_of_watchdog("watch-02", "DECIDED: No bin", 1)
            .unwrap();
        db.record_decisions_of_watchdog("watch-01", "DECIDED: Only English texts", 1)
            .unwrap();
        let rows = listed(&db, "lead");
        assert_eq!(
            (&rows[0]["by"], &rows[1]["by"]),
            (&Value::Null, &json!("Hunter"))
        );
        // Alpha did the work itself when it has no Hunter.
        add(&db, "alone", "alpha", None, "Fix it");
        add(
            &db,
            "watch-03",
            "watchdog",
            Some("alone"),
            "Review the last commit",
        );
        db.record_decisions_of_watchdog("watch-03", "DECIDED: No bin", 1)
            .unwrap();
        assert_eq!(texts(&db, "alone"), ["No bin"]);
    }
}
