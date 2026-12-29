//! Choices that belong to the user: questions an agent asked and assumptions it made.
//!
//! ```text
//! question    open ──► answered          the user chose
//!               └────► assumed           nobody answered, the agent took its own advice
//! assumption  assumed ─► answered        the user corrected it
//!               └────► accepted          the user agreed
//! answered, accepted ──► gone            the user no longer stands by it
//! assumption  assumed ─► gone            the agent took back its own repeat
//! ```
//! An agent never waits inside the tool call. What it has to hear is kept in `message` until
//! the daemon has put it in the run's inbox, so a restart loses neither question nor answer.
use super::*;
use crate::features::{Features, ASSUMPTIONS, FILES, QUESTIONS};
use crate::private_chat::accept_all;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS decisions (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
 project TEXT NOT NULL,
 kind TEXT NOT NULL CHECK(kind IN ('question','assumption')),
 body TEXT NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('open','assumed','answered','accepted')),
 answer TEXT,
 message TEXT,
 due_ms INTEGER,
 created_ms INTEGER NOT NULL,
 resolved_ms INTEGER
);
CREATE INDEX IF NOT EXISTS decisions_run ON decisions(run_id,id);
CREATE INDEX IF NOT EXISTS decisions_project ON decisions(project,status,id);
"#;

pub const TOOLS: [&str; 3] = ["ask_user", "note_assumption", "read_decisions"];

const MAX_BODY_BYTES: usize = 16 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    detail: String,
    options: Vec<Choice>,
    recommended: String,
    /// False when going the wrong way cannot be taken back, such as publishing or deleting.
    reversible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagram: Option<Diagram>,
    /// A CLI holds its turn until this is answered, so the answer needs no message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    live: bool,
    /// The user may choose several options.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    many: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    id: String,
    label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    summary: String,
    /// What the user gets with this choice, in the same words for every choice.
    #[serde(default)]
    outcomes: BTreeMap<String, String>,
    /// Diagram parts this choice uses, each with what happens there.
    #[serde(default)]
    parts: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Diagram {
    parts: Vec<Part>,
    #[serde(default)]
    links: Vec<Link>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    id: String,
    label: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    from: String,
    to: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assumption {
    decided: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    because: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    instead: String,
}

/// The other form of `note_assumption`: the agent's own entry was a repeat.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeBack {
    take_back: i64,
}

/// What the user did with a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionReply {
    /// Two options mean "try both and compare".
    Answer {
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        note: String,
        /// Notes the user put on parts of the diagram.
        #[serde(default)]
        parts: BTreeMap<String, String>,
    },
    Accept,
    /// Takes a settled decision out of the history, so no agent goes by it any more.
    Forget,
}

/// A message the daemon still has to hand to a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionMessage {
    pub id: i64,
    pub run_id: String,
    pub inbox_id: String,
    pub body: String,
}

fn invalid(s: impl Into<String>) -> StoreError {
    StoreError::InvalidData(s.into())
}

fn within(name: &str, s: &str, max: usize) -> Result<(), StoreError> {
    let n = s.trim().chars().count();
    if n == 0 || n > max || s.contains('\0') {
        return Err(invalid(format!("{name}: use 1–{max} characters")));
    }
    Ok(())
}

fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, StoreError> {
    serde_json::from_value(input).map_err(|e| invalid(e.to_string()))
}

impl Question {
    fn check(&self) -> Result<(), StoreError> {
        within("title", &self.title, 160)?;
        if !self.detail.is_empty() {
            within("detail", &self.detail, 600)?;
        }
        if !(2..=4).contains(&self.options.len()) {
            return Err(invalid("options: give 2 to 4"));
        }
        let mut parts = BTreeSet::new();
        if let Some(d) = &self.diagram {
            if !(2..=8).contains(&d.parts.len()) || d.links.len() > 12 {
                return Err(invalid("diagram: use 2 to 8 parts and at most 12 links"));
            }
            for p in &d.parts {
                within("part label", &p.label, 28)?;
                if !parts.insert(p.id.as_str()) {
                    return Err(invalid(format!("diagram: part {} appears twice", p.id)));
                }
            }
            for l in &d.links {
                if l.from == l.to
                    || ![&l.from, &l.to]
                        .iter()
                        .all(|id| parts.contains(id.as_str()))
                {
                    return Err(invalid("diagram: a link names a part that is not there"));
                }
            }
        }
        let mut ids = BTreeSet::new();
        for o in &self.options {
            within("option id", &o.id, 32)?;
            within("option label", &o.label, 48)?;
            if !o.summary.is_empty() {
                within("option summary", &o.summary, 160)?;
            }
            if !ids.insert(o.id.as_str()) {
                return Err(invalid(format!("option {} appears twice", o.id)));
            }
            if o.outcomes.len() > 4 || !o.outcomes.keys().eq(self.options[0].outcomes.keys()) {
                return Err(invalid(
                    "outcomes: give every option the same names, at most 4, so they compare",
                ));
            }
            for (name, value) in &o.outcomes {
                within("outcome name", name, 40)?;
                within("outcome", value, 90)?;
            }
            for (id, what) in &o.parts {
                within("what happens at a part", what, 36)?;
                if !parts.contains(id.as_str()) {
                    return Err(invalid(format!("option {}: no diagram part {id}", o.id)));
                }
            }
        }
        if !ids.contains(self.recommended.as_str()) {
            return Err(invalid("recommended: name one of the options"));
        }
        Ok(())
    }

    fn label(&self, id: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|o| o.id == id)
            .map(|o| o.label.as_str())
    }
}

pub fn schemas(key: &str) -> Vec<Value> {
    let text = |about: &str| json!({"type":"string","description":about});
    let map = |about: &str| json!({"type":"object","description":about,"additionalProperties":{"type":"string"}});
    let question = json!({
        "title": text("The question in one short sentence, in the user's language, without code terms."),
        "detail": text("Why it matters. Optional, at most 600 characters."),
        "options": {"type":"array","minItems":2,"maxItems":4,"items":{"type":"object","properties":{
            "id": text("Short id"),
            "label": text("At most 48 characters"),
            "summary": text("One line"),
            "outcomes": map("What the user gets with this option, by name, e.g. {\"If a file is damaged\":\"Only the preview closes\"}. Use the same names in every option."),
            "parts": map("Diagram part id to what happens there with this option, at most 36 characters each.")
        },"required":["id","label"],"additionalProperties":false}},
        "recommended": text("Id of the option you would take"),
        "reversible": {"type":"boolean","description":"false if the wrong choice cannot be taken back (publish, delete, send, pay, migrate data)."},
        "diagram": {"type":"object","description":"Add one when the options change where something happens or how parts connect.","properties":{
            "parts": {"type":"array","minItems":2,"maxItems":8,"items":{"type":"object","properties":{"id":text("Short id"),"label":text("At most 28 characters")},"required":["id","label"],"additionalProperties":false}},
            "links": {"type":"array","maxItems":12,"items":{"type":"object","properties":{"from":text("Part id"),"to":text("Part id")},"required":["from","to"],"additionalProperties":false}}
        },"required":["parts"],"additionalProperties":false}
    });
    let assumption = json!({
        "decided": text("What you decided, in one sentence, in the user's language. Always needed, except with take_back."),
        "because": text("Why. One sentence."),
        "instead": text("The one other way, as a short instruction the user can choose with one press, such as \"Use ISO dates\". At most 80 characters. Leave it out when there is no single other way."),
        "take_back": {"type":"integer","description":"Only when Dingo told you that your new entry is similar to another and both are the same decision: the number of your entry. Send it alone, without the other fields."}
    });
    [
        (TOOLS[0], "Ask the user to choose when the answer changes what you build and you cannot find it out yourself. Returns at once and tells you whether to continue or to wait. Look at read_decisions first and never ask the same thing twice.", question, vec!["title","options","recommended","reversible"]),
        (TOOLS[1], "Record something you decided without asking that the user might have wanted differently. The user sees the list when you finish and can correct it.", assumption, vec![]),
        (TOOLS[2], "Read what the user already decided in this project. Newest first.", json!({}), vec![]),
    ]
    .into_iter()
    .map(|(name, about, properties, required)| {
        json!({"name":name,"description":about,(key):{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    })
    .collect()
}

struct Row {
    id: i64,
    run_id: String,
    kind: String,
    body: Value,
    status: String,
    answer: Option<Value>,
    due_ms: Option<i64>,
    created_ms: i64,
    resolved_ms: Option<i64>,
}

const COLS: &str = "id,run_id,kind,body,status,answer,due_ms,created_ms,resolved_ms";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or(Value::Null);
    Ok(Row {
        id: r.get(0)?,
        run_id: r.get(1)?,
        kind: r.get(2)?,
        body: json(r.get(3)?),
        status: r.get(4)?,
        answer: r.get::<_, Option<String>>(5)?.map(json),
        due_ms: r.get(6)?,
        created_ms: r.get(7)?,
        resolved_ms: r.get(8)?,
    })
}

impl Row {
    fn json(&self) -> Value {
        json!({"id":self.id,"run_id":self.run_id,"kind":self.kind,"body":self.body,
               "status":self.status,"answer":self.answer,"due_ms":self.due_ms,
               "created_ms":self.created_ms,"resolved_ms":self.resolved_ms})
    }

    /// What the user answered, in their words and those of the options.
    fn spoken_answer(&self) -> String {
        let Ok(q) = parse::<Question>(self.body.clone()) else {
            return String::new();
        };
        let Some(Ok(DecisionReply::Answer { options, note, .. })) =
            self.answer.clone().map(parse::<DecisionReply>)
        else {
            return String::new();
        };
        let mut said: Vec<&str> = options.iter().filter_map(|o| q.label(o)).collect();
        said.extend((!note.trim().is_empty()).then_some(note.as_str()));
        said.join(", ")
    }

    /// The decision in one line, for an agent that reads the history.
    fn line(&self) -> String {
        if self.kind == "assumption" {
            let decided = self.body["decided"].as_str().unwrap_or_default();
            return match self.answer.as_ref().and_then(|a| a["note"].as_str()) {
                Some(note) => format!("Corrected: {decided} → {note}"),
                None => format!("Agreed: {decided}"),
            };
        }
        let title = self.body["title"].as_str().unwrap_or_default();
        let said = match (&self.answer, parse::<Question>(self.body.clone())) {
            (Some(a), Ok(q)) => match parse::<DecisionReply>(a.clone()) {
                Ok(DecisionReply::Answer { options, note, .. }) => {
                    let mut said: Vec<&str> = options.iter().filter_map(|o| q.label(o)).collect();
                    said.extend((!note.is_empty()).then_some(note.as_str()));
                    said.join(" · ")
                }
                // The agent had gone the recommended way, and the user left it at that.
                Ok(_) => q.label(&q.recommended).unwrap_or_default().to_owned(),
                Err(_) => String::new(),
            },
            _ => String::new(),
        };
        format!("{title} → {said}")
    }
}

/// Questions of a CLI that holds its turn for the answers. Whatever ends the wait takes the ones
/// without an answer away again.
struct LiveQuestions {
    store: SqliteStore,
    ids: Vec<i64>,
}

impl Drop for LiveQuestions {
    fn drop(&mut self) {
        if let Ok(conn) = self.store.lock_conn() {
            for id in &self.ids {
                let _ = conn.execute("DELETE FROM decisions WHERE id=? AND status='open'", [id]);
            }
        }
    }
}

/// Puts `questions`, in the form of Claude Code's `AskUserQuestion`, in front of the user and waits
/// for all answers. The result has the text of each question with its answer.
pub(crate) fn ask_and_wait(
    ctx: &crate::tools::ToolRunContext,
    questions: &Value,
) -> Result<BTreeMap<String, String>, String> {
    let store = SqliteStore::open(&ctx.data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let (_, project) = store
        .decision_project(&ctx.run_id)
        .map_err(|e| e.to_string())?;
    let features = Features::load(&ctx.data_dir).unwrap_or_default();
    if !features.enabled(QUESTIONS, Some(&project)) {
        return Err("The user turned questions off. Decide yourself and say so.".to_owned());
    }
    let mut asked = LiveQuestions {
        store,
        ids: Vec::new(),
    };
    let mut texts = Vec::new();
    for question in questions.as_array().into_iter().flatten() {
        let text = question["question"].as_str().unwrap_or_default().to_owned();
        let options: Vec<Choice> = question["options"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(at, option)| Choice {
                id: format!("o{at}"),
                label: option["label"].as_str().unwrap_or_default().to_owned(),
                summary: option["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                outcomes: BTreeMap::new(),
                parts: BTreeMap::new(),
            })
            .collect();
        let body = Question {
            title: text.clone(),
            detail: String::new(),
            options,
            recommended: String::new(),
            reversible: false,
            diagram: None,
            live: true,
            many: question["multiSelect"] == true,
        };
        let id = asked
            .store
            .insert_decision(
                &ctx.run_id,
                &project,
                "question",
                &json!(body),
                "open",
                None,
                now_ms(),
            )
            .map_err(|e| e.to_string())?;
        asked.ids.push(id);
        texts.push(text);
    }
    let _waiting = crate::permissions::WaitingForUser::enter(&ctx.run_id);
    let mut answers = BTreeMap::new();
    for (id, text) in asked.ids.iter().zip(texts) {
        let answer = loop {
            if crate::tools::is_run_cancelled() {
                return Err("The user stopped the run.".to_owned());
            }
            let row = asked
                .store
                .decision_rows("id=CAST(?1 AS INTEGER)", &id.to_string())
                .map_err(|e| e.to_string())?
                .pop()
                .ok_or("The question is gone.")?;
            if row.status == "answered" {
                break row.spoken_answer();
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        answers.insert(text, answer);
    }
    Ok(answers)
}

impl SqliteStore {
    fn decision_project(&self, run_id: &str) -> Result<(RunRecord, String), StoreError> {
        let run = self
            .get_run(run_id)?
            .ok_or_else(|| invalid("Unknown session"))?;
        let project = canonical_project_key(&run.project_root);
        Ok((run, project))
    }

    /// What an agent is told about decisions at the start of a turn.
    pub(crate) fn decision_hint(&self, run_id: &str, features: &Features) -> Option<String> {
        let (run, project) = self.decision_project(run_id).ok()?;
        let on = |id| features.enabled(id, Some(&project));
        let mut out = String::new();
        if on(QUESTIONS) {
            out.push_str("\nWhen a choice belongs to the user and you cannot find the answer yourself, call ask_user instead of guessing or asking in prose.");
        }
        if on(ASSUMPTIONS) {
            out.push('\n');
            if crate::role_id_for_name(&run.role_name) == "watchdog" {
                out.push_str("When you review the work of another agent: ");
                out.push_str(&self.ask_the_watchdog(run_id));
            } else {
                out.push_str(&super::decided::hint());
            }
        }
        if on(FILES) && features.option(FILES, "in_chat", Some(&project)) != "none" {
            out.push_str("\nThe files you make appear as buttons under your answer. Do not tell the user how to open them.");
        }
        let known: i64 = self
            .lock_conn()
            .ok()?
            .query_row(
                "SELECT COUNT(*) FROM decisions WHERE project=? AND status IN ('answered','accepted')",
                [&project],
                |r| r.get(0),
            )
            .ok()?;
        if known > 0 {
            out.push_str(&format!(
                "\nThe user already settled {known} decisions in this project. Check read_decisions before you ask or assume."
            ));
        }
        (!out.is_empty()).then_some(out)
    }

    pub(crate) fn decision_tool(
        &self,
        run_id: &str,
        name: &str,
        input: Value,
        features: &Features,
        now: i64,
    ) -> Result<String, StoreError> {
        let (_, project) = self.decision_project(run_id)?;
        let project_key = Some(project.as_str());
        match name {
            "ask_user" => {
                if !features.enabled(QUESTIONS, project_key) {
                    return Err(invalid(
                        "The user turned questions off. Decide yourself and say so in your reply",
                    ));
                }
                let q: Question = parse(input)?;
                q.check()?;
                let recommended = q.label(&q.recommended).unwrap_or_default().to_owned();
                let policy = features.option(QUESTIONS, "no_answer", project_key);
                let (status, due) = match (policy.as_str(), q.reversible) {
                    ("continue", true) => ("assumed", None),
                    ("timeout", true) => {
                        let minutes: i64 = features
                            .option(QUESTIONS, "wait_minutes", project_key)
                            .parse()
                            .unwrap_or(15);
                        ("open", Some(now + minutes * 60_000))
                    }
                    _ => ("open", None),
                };
                let id = self.insert_decision(
                    run_id,
                    &project,
                    "question",
                    &json!(q),
                    status,
                    due,
                    now,
                )?;
                Ok(if status == "assumed" {
                    format!("Question #{id} is in front of the user. Continue with \"{recommended}\" now. If the user chooses differently you get a message; then change course.")
                } else {
                    format!("Question #{id} is in front of the user. Do not do anything that depends on the answer. Finish independent work, then end your turn. The answer arrives as a new message. Do not poll.")
                })
            }
            "note_assumption" => {
                if !features.enabled(ASSUMPTIONS, project_key) {
                    return Ok("The user does not keep a list of assumptions. Mention it in your reply if it matters.".into());
                }
                if input.get("take_back").is_some() {
                    let TakeBack { take_back: id } = parse(input)?;
                    self.take_back_decision(run_id, id)?;
                    return Ok(format!("#{id} is off the list. Continue."));
                }
                let a: Assumption = parse(input)?;
                within("decided", &a.decided, 240)?;
                for (name, s, max) in [("because", &a.because, 240), ("instead", &a.instead, 80)] {
                    if !s.is_empty() {
                        within(name, s, max)?;
                    }
                }
                if let Some(id) = self.same_decision(run_id, &a.decided) {
                    return Ok(format!("Already on the list as #{id}. Continue."));
                }
                let id = self.insert_decision(
                    run_id,
                    &project,
                    "assumption",
                    &json!(a),
                    "assumed",
                    None,
                    now,
                )?;
                Ok(match self.repeat_notice(run_id, id) {
                    Some(notice) => format!("Recorded as #{id}. {notice}"),
                    None => format!("Recorded as #{id}. Continue."),
                })
            }
            "read_decisions" => {
                let rows = self.decision_rows(
                    "project=?1 AND status IN ('answered','accepted') ORDER BY resolved_ms DESC, id DESC LIMIT 40",
                    &project,
                )?;
                if rows.is_empty() {
                    return Ok("The user has not settled any decision in this project yet.".into());
                }
                Ok(rows.iter().map(Row::line).collect::<Vec<_>>().join("\n"))
            }
            _ => Err(invalid("Unknown decision tool")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_decision(
        &self,
        run_id: &str,
        project: &str,
        kind: &str,
        body: &Value,
        status: &str,
        due: Option<i64>,
        now: i64,
    ) -> Result<i64, StoreError> {
        let body = body.to_string();
        if body.len() > MAX_BODY_BYTES {
            return Err(invalid("Too long. Shorten the texts"));
        }
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO decisions(run_id,project,kind,body,status,due_ms,created_ms) VALUES(?,?,?,?,?,?,?)",
            params![run_id, project, kind, body, status, due, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    fn decision_rows(&self, filter: &str, arg: &str) -> Result<Vec<Row>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(&format!("SELECT {COLS} FROM decisions WHERE {filter}"))?;
        let rows = stmt.query_map([arg], row)?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Decisions of one session, oldest first.
    pub fn run_decisions(&self, run_id: &str) -> Result<Vec<Value>, StoreError> {
        let rows = self.decision_rows("run_id=?1 ORDER BY id LIMIT 200", run_id)?;
        Ok(rows.iter().map(Row::json).collect())
    }

    /// Everything still in the user's hands, in every project: open questions first, the oldest
    /// on top. What an agent already went ahead with follows, newest first.
    pub fn waiting_decisions(&self) -> Result<Vec<Value>, StoreError> {
        let rows = self.decision_rows(
            "status IN ('open','assumed') AND ?1='' ORDER BY status='assumed', kind='assumption', CASE status WHEN 'open' THEN id ELSE -id END LIMIT 200",
            "",
        )?;
        rows.iter()
            .map(|row| {
                let mut json = row.json();
                if row.kind == "question" && row.status == "assumed" {
                    json["said_since"] = self.said_since(&row.run_id, row.created_ms)?.into();
                }
                Ok(json)
            })
            .collect()
    }

    /// Whether the user has written to the session after `since_ms`. The chat then no longer holds
    /// an assumed question up to them. That is no answer: they may have said the opposite, so the
    /// question itself stays as it is.
    fn said_since(&self, run_id: &str, since_ms: i64) -> Result<bool, StoreError> {
        {
            let conn = self.lock_conn()?;
            // From the newest event back to the question, however long the session is.
            let mut stmt = conn.prepare_cached(
                "SELECT created_at_ms, CASE WHEN role='user' THEN payload_json END
                 FROM events WHERE run_id=?1 ORDER BY seq DESC",
            )?;
            let mut events = stmt.query([run_id])?;
            while let Some(event) = events.next()? {
                let arrived: i64 = event.get(0)?;
                if arrived <= since_ms {
                    break;
                }
                let Some(payload) = event.get::<_, Option<String>>(1)? else {
                    continue;
                };
                let said: Value = serde_json::from_str(&payload)?;
                let written = said["written_ms"].as_i64().unwrap_or(arrived);
                let by_lead = |text: &str| text.starts_with(crate::inbox::LEAD_SAYS);
                if written > since_ms && said["text"].as_str().is_some_and(|text| !by_lead(text)) {
                    return Ok(true);
                }
            }
        }
        Ok(self
            .data_dir()
            .is_some_and(|dir| crate::inbox::holds_word_of_the_user(dir, run_id, since_ms)))
    }

    /// The history for one project, newest first.
    pub fn settled_decisions(&self, project_root: &Path) -> Result<Vec<Value>, StoreError> {
        let rows = self.decision_rows(
            "project=?1 AND status IN ('answered','accepted') ORDER BY resolved_ms DESC, id DESC LIMIT 200",
            &canonical_project_key(project_root),
        )?;
        Ok(rows.iter().map(Row::json).collect())
    }

    /// Records what the user said. The agent hears about it only when that changes its course.
    /// In a private session it gives [`Accepted::left`].
    pub fn reply_decision(
        &self,
        id: i64,
        reply: &DecisionReply,
        now: i64,
    ) -> Result<Option<u64>, StoreError> {
        let found = self
            .decision_rows("id=CAST(?1 AS INTEGER)", &id.to_string())?
            .pop()
            .ok_or_else(|| invalid("This decision no longer exists"))?;
        let (reply, left) = &self.accept_reply(&found.run_id, reply)?;
        let (status, message) = match reply {
            DecisionReply::Forget => {
                // An answer still on its way to an agent has to arrive first.
                let changed = self.lock_conn()?.execute(
                    "DELETE FROM decisions WHERE id=? AND message IS NULL AND status IN ('answered','accepted')",
                    [id],
                )?;
                return if changed == 1 {
                    Ok(None)
                } else {
                    Err(invalid("This decision is still in use"))
                };
            }
            DecisionReply::Accept if found.status == "assumed" => ("accepted", None),
            DecisionReply::Accept => return Err(invalid("Choose an option first")),
            DecisionReply::Answer {
                options,
                note,
                parts,
            } => {
                for s in std::iter::once(note).chain(parts.values()) {
                    if !s.is_empty() {
                        within("note", s, 2000)?;
                    }
                }
                (
                    "answered",
                    self.answer_message(&found, options, note, parts)?,
                )
            }
        };
        let changed = self.lock_conn()?.execute(
            "UPDATE decisions SET status=?1,answer=?2,message=?3,due_ms=NULL,resolved_ms=?4
             WHERE id=?5 AND status IN ('open','assumed')",
            params![status, json!(reply).to_string(), message, now, id],
        )?;
        if changed != 1 {
            return Err(invalid("This was already settled"));
        }
        Ok(*left)
    }

    /// The reply with only what may be stored and sent. The options are names that the agent has
    /// given, and one that it has not given is refused later.
    fn accept_reply(
        &self,
        run_id: &str,
        reply: &DecisionReply,
    ) -> Result<(DecisionReply, Option<u64>), StoreError> {
        let run = self.get_run(run_id)?;
        let (
            DecisionReply::Answer {
                options,
                note,
                parts,
            },
            Some(data_dir),
            Some(run),
        ) = (reply, self.data_dir(), run)
        else {
            return Ok((reply.clone(), None));
        };
        let typed: Vec<UserText> = std::iter::once(note)
            .chain(parts.values())
            .map(|text| text.as_str().into())
            .collect();
        let typed: Vec<&UserText> = typed.iter().collect();
        let mut said = accept_all(data_dir, &run.project_root, &typed)?.into_iter();
        let left = said.as_slice().iter().filter_map(Accepted::left);
        let left = left.reduce(|all, one| all + one);
        let mut next = || said.next().map(Accepted::into_text).unwrap_or_default();
        let accepted = DecisionReply::Answer {
            options: options.clone(),
            note: next(),
            parts: parts.keys().map(|id| (id.clone(), next())).collect(),
        };
        Ok((accepted, left))
    }

    fn answer_message(
        &self,
        found: &Row,
        options: &[String],
        note: &str,
        parts: &BTreeMap<String, String>,
    ) -> Result<Option<String>, StoreError> {
        let id = found.id;
        if found.kind == "assumption" {
            if note.trim().is_empty() || !options.is_empty() {
                return Err(invalid("Say what should be different"));
            }
            let decided = found.body["decided"].as_str().unwrap_or_default();
            let (who, then) = match (found.body["by"].as_str(), &found.body["found_by"]) {
                (Some(by), _) => (
                    format!("{by} decided"),
                    "Have that changed, and say what changed.",
                ),
                (None, Value::Null) => (
                    "You decided".to_owned(),
                    "Change what you built on it, and say what changed.",
                ),
                (None, _) => (
                    "Decided in this session without asking".to_owned(),
                    "Change what was built on it, or have it changed, and say what changed.",
                ),
            };
            return Ok(Some(format!(
                "[assumption #{id} corrected] {who}: {decided}\nThe user wants instead: {note}\n{then}"
            )));
        }
        let q: Question = parse(found.body.clone())?;
        let labels: Vec<&str> = options
            .iter()
            .map(|o| {
                q.label(o)
                    .ok_or_else(|| invalid("That option does not exist"))
            })
            .collect::<Result<_, _>>()?;
        if q.live {
            return match labels.len() {
                0 if note.trim().is_empty() => Err(invalid("Choose an option or write a note")),
                2.. if !q.many => Err(invalid("Choose one option")),
                _ => Ok(None),
            };
        }
        let mut out = format!("[answer to question #{id}] {}\n", q.title);
        match labels.as_slice() {
            [] if note.trim().is_empty() => {
                return Err(invalid("Choose an option or write a note"))
            }
            [] => out.push_str("The user chose none of the options."),
            [one] => {
                // The agent already went this way, so there is nothing to tell it.
                if found.status == "assumed"
                    && options[0] == q.recommended
                    && note.trim().is_empty()
                    && parts.is_empty()
                {
                    return Ok(None);
                }
                out.push_str(&format!("The user chose: {one}"));
            }
            [a, b] if options[0] != options[1] => {
                let (run, _) = self.decision_project(&found.run_id)?;
                if run.bot_id.as_deref() != Some("alpha") {
                    return Err(invalid("Only Alpha can try two ways at once"));
                }
                out.push_str(&format!(
                    "The user wants to see both: {a} and {b}. Start one Hunter per way with spawn_subagent, tell each which way to build, then compare the two results for the user and ask which one stays. Merge neither."
                ));
            }
            _ => return Err(invalid("Choose at most two different options")),
        }
        if !note.trim().is_empty() {
            out.push_str(&format!("\nNote from the user: {note}"));
        }
        for (part, text) in parts {
            let label = q
                .diagram
                .iter()
                .flat_map(|d| &d.parts)
                .find(|p| p.id == *part)
                .map(|p| p.label.as_str())
                .ok_or_else(|| invalid("That part is not in the diagram"))?;
            out.push_str(&format!("\nAbout \"{label}\": {text}"));
        }
        if found.status == "assumed" {
            out.push_str("\nYou continued with your own recommendation meanwhile. Change course where this differs.");
        }
        Ok(Some(out))
    }

    /// Lets questions whose time is up go the recommended way.
    pub fn expire_decisions(&self, now: i64) -> Result<(), StoreError> {
        let due = self.decision_rows(
            "status='open' AND due_ms IS NOT NULL AND due_ms<=CAST(?1 AS INTEGER)",
            &now.to_string(),
        )?;
        for d in due {
            let q: Question = parse(d.body)?;
            let message = format!(
                "[question #{}] {}\nThe user did not answer in time. Continue with \"{}\". If the user chooses differently later you get a message.",
                d.id, q.title, q.label(&q.recommended).unwrap_or_default()
            );
            self.lock_conn()?.execute(
                "UPDATE decisions SET status='assumed',message=?1,due_ms=NULL WHERE id=?2 AND status='open'",
                params![message, d.id],
            )?;
        }
        Ok(())
    }

    /// Messages no inbox holds yet.
    pub fn unsent_decisions(&self) -> Result<Vec<DecisionMessage>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id,run_id,status,message FROM decisions WHERE message IS NOT NULL ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let id = r.get(0)?;
                let status: String = r.get(2)?;
                Ok(DecisionMessage {
                    id,
                    run_id: r.get(1)?,
                    inbox_id: format!("decision-{id}-{status}"),
                    body: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Only clears the message that was sent: a newer answer may have replaced it meanwhile.
    pub fn decision_sent(&self, sent: &DecisionMessage) -> Result<(), StoreError> {
        self.lock_conn()?.execute(
            "UPDATE decisions SET message=NULL WHERE id=? AND message=?",
            params![sent.id, sent.body],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> SqliteStore {
        let db = SqliteStore::open_in_memory().unwrap();
        for (id, bot) in [("a", "alpha"), ("h", "hunter")] {
            let mut r = crate::store::tests::sample_run(id, 1);
            r.bot_id = Some(bot.into());
            db.insert_run(&r).unwrap();
        }
        db
    }

    fn question(reversible: bool) -> Value {
        json!({
            "title":"Where should files be converted?","recommended":"helper","reversible":reversible,
            "options":[
                {"id":"helper","label":"In its own process","outcomes":{"If a file is damaged":"Only the preview closes"},"parts":{"w":"converts here"}},
                {"id":"inside","label":"Inside Dingo","outcomes":{"If a file is damaged":"Dingo may stop"},"parts":{"d":"converts here"}}
            ],
            "diagram":{"parts":[{"id":"d","label":"Dingo"},{"id":"w","label":"Provider"}],"links":[{"from":"d","to":"w"}]}
        })
    }

    fn with(options: Value) -> Features {
        let mut f = Features::default();
        let change = json!({"id":QUESTIONS,"options":options});
        f.change(&serde_json::from_value(change).unwrap()).unwrap();
        f
    }

    fn answer(options: &[&str], note: &str) -> DecisionReply {
        DecisionReply::Answer {
            options: options.iter().map(|s| s.to_string()).collect(),
            note: note.into(),
            parts: BTreeMap::new(),
        }
    }

    fn status(db: &SqliteStore, run: &str) -> String {
        db.run_decisions(run).unwrap()[0]["status"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn the_no_answer_setting_decides_whether_an_agent_waits() {
        for (policy, reversible, expected) in [
            ("continue", true, "assumed"),
            ("continue", false, "open"),
            ("wait", true, "open"),
            ("timeout", false, "open"),
        ] {
            let db = db();
            let f = with(json!({"no_answer":policy}));
            let told = db
                .decision_tool("a", "ask_user", question(reversible), &f, 0)
                .unwrap();
            assert_eq!(status(&db, "a"), expected, "{policy} {reversible}");
            assert_eq!(told.contains("end your turn"), expected == "open");
            // Nothing that cannot be taken back happens because time passed.
            db.expire_decisions(i64::MAX).unwrap();
            assert_eq!(status(&db, "a"), expected, "{policy} {reversible}");
        }
    }

    #[test]
    fn a_later_message_of_the_user_puts_an_assumed_question_out_of_the_chat() {
        let dir = std::env::temp_dir().join(format!("dg-said-since-{}", uuid::Uuid::new_v4()));
        let db = SqliteStore::open(&dir.join("state.db")).unwrap();
        db.insert_run(&crate::store::tests::sample_run("a", 1))
            .unwrap();
        let f = with(json!({"no_answer":"continue"}));
        // Everything below arrives after this, so only the time of writing can tell.
        let asked = now_ms() - 60_000;
        db.decision_tool("a", "ask_user", question(true), &f, asked)
            .unwrap();
        db.decision_tool("a", "ask_user", question(false), &f, asked)
            .unwrap();
        let shown = || {
            let rows = db.waiting_decisions().unwrap();
            let of = |status: &str| rows.iter().find(|r| r["status"] == status).unwrap().clone();
            assert!(of("open")["said_since"].is_null(), "an open one waits on");
            of("assumed")["said_since"].as_bool().unwrap()
        };
        let say = |id: &str, body: &str, at: i64| {
            let lane = crate::inbox::DeliveryLane::Steer;
            crate::inbox::enqueue_message(&dir, "a", id, lane, body, false, at).unwrap();
        };
        assert!(!shown());

        // Written before the question, and read after it.
        db.append_written("a", 0, "Go on", Some(asked - 1)).unwrap();
        // What is not from the user.
        let lead = format!("{}Hurry up", crate::inbox::LEAD_SAYS);
        db.append_written("a", 0, &lead, Some(asked + 1)).unwrap();
        let text = "Done".to_owned();
        db.append_event("a", 0, "alpha", &AgentEvent::TextDelta { text })
            .unwrap();
        say(
            "decision-7-answered",
            "[answer to question #7] x",
            asked + 1,
        );
        say("child-completed-x", "[subagent notification] x", asked + 1);
        say("steer-lead-1", &lead, asked + 1);
        say("steer-early", "Go on", asked - 1);
        assert!(!shown());

        // Still unread by the agent, then in the chat.
        say("later-steer-2", "No, the other way", asked + 1);
        assert!(shown());
        crate::inbox::drain_steer_messages(&dir, "a").unwrap();
        assert!(!shown());
        db.append_written("a", 0, "No, the other way", Some(asked + 1))
            .unwrap();
        assert!(shown());

        // It counts as no answer: nothing is settled, and the user can still change it.
        let read = db.decision_tool("a", "read_decisions", json!({}), &f, asked);
        assert!(read.unwrap().contains("not settled any decision"));
        db.reply_decision(1, &answer(&["inside"], ""), now_ms())
            .unwrap();
        assert!(db.unsent_decisions().unwrap()[0]
            .body
            .contains("Inside Dingo"));
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_message_without_a_time_of_writing_counts_from_its_arrival() {
        let db = db();
        let f = with(json!({"no_answer":"continue"}));
        let say = |text: &str| {
            let text = text.to_owned();
            db.append_event("a", 0, "user", &AgentEvent::TextDelta { text })
                .unwrap();
        };
        say("An older build kept no time");
        let soon = now_ms() + 1;
        db.decision_tool("a", "ask_user", question(true), &f, soon)
            .unwrap();
        assert_eq!(db.waiting_decisions().unwrap()[0]["said_since"], false);
        std::thread::sleep(std::time::Duration::from_millis(5));
        say("Go on");
        assert_eq!(db.waiting_decisions().unwrap()[0]["said_since"], true);
    }

    #[test]
    fn a_question_that_times_out_can_still_be_answered() {
        let db = db();
        let f = with(json!({"no_answer":"timeout","wait_minutes":"5"}));
        db.decision_tool("a", "ask_user", question(true), &f, 0)
            .unwrap();
        db.expire_decisions(299_999).unwrap();
        assert_eq!(status(&db, "a"), "open");
        db.expire_decisions(300_000).unwrap();
        assert_eq!(status(&db, "a"), "assumed");
        let first = db.unsent_decisions().unwrap().remove(0);
        assert!(first.body.contains("In its own process"));
        db.reply_decision(1, &answer(&["inside"], ""), 1).unwrap();
        // The late answer replaces the message, and sending the old one must not drop it.
        db.decision_sent(&first).unwrap();
        let late = db.unsent_decisions().unwrap().remove(0);
        assert!(late.body.contains("chose: Inside Dingo") && late.body.contains("Change course"));
        assert_ne!(late.inbox_id, first.inbox_id);
        db.decision_sent(&late).unwrap();
        assert!(db.unsent_decisions().unwrap().is_empty());
        assert!(db.reply_decision(1, &answer(&["helper"], ""), 2).is_err());
    }

    #[test]
    fn an_agent_knows_that_the_user_opens_files_with_a_click() {
        let db = db();
        let hint = |f: &Features| db.decision_hint("a", f).unwrap_or_default();
        assert!(hint(&Features::default()).contains("how to open them"));
        let hidden = json!({"everywhere": {"files": {"options": {"in_chat": "none"}}}});
        assert!(!hint(&serde_json::from_value(hidden).unwrap()).contains("how to open them"));
    }

    #[test]
    fn agreeing_with_what_the_agent_did_does_not_wake_it() {
        let db = db();
        let f = Features::default();
        db.decision_tool("a", "ask_user", question(true), &f, 0)
            .unwrap();
        db.decision_tool(
            "a",
            "note_assumption",
            json!({"decided":"Reports use A4"}),
            &f,
            0,
        )
        .unwrap();
        db.reply_decision(1, &answer(&["helper"], ""), 1).unwrap();
        db.reply_decision(2, &DecisionReply::Accept, 1).unwrap();
        assert!(db.unsent_decisions().unwrap().is_empty());
        assert!(db.waiting_decisions().unwrap().is_empty());
        let read = db
            .decision_tool("h", "read_decisions", json!({}), &f, 2)
            .unwrap();
        assert!(read.contains("Where should files be converted? → In its own process"));
        assert!(read.contains("Agreed: Reports use A4"));
        db.decision_tool("a", "ask_user", question(true), &f, 2)
            .unwrap();
        db.reply_decision(1, &DecisionReply::Forget, 3).unwrap();
        db.reply_decision(3, &DecisionReply::Accept, 3).unwrap();
        let read = db
            .decision_tool("h", "read_decisions", json!({}), &f, 3)
            .unwrap();
        assert!(read.contains("converted? → In its own process"), "{read}");
        db.reply_decision(2, &DecisionReply::Forget, 3).unwrap();
        assert!(db.reply_decision(2, &DecisionReply::Forget, 3).is_err());
        let read = db
            .decision_tool("h", "read_decisions", json!({}), &f, 4)
            .unwrap();
        assert!(!read.contains("A4"));
    }

    #[test]
    fn a_correction_and_notes_on_the_diagram_reach_the_agent() {
        let db = db();
        let f = Features::default();
        db.decision_tool(
            "a",
            "note_assumption",
            json!({"decided":"Reports use A4"}),
            &f,
            0,
        )
        .unwrap();
        assert!(db.reply_decision(1, &answer(&[], " "), 1).is_err());
        db.reply_decision(1, &answer(&[], "Use Letter"), 1).unwrap();
        assert!(db.unsent_decisions().unwrap()[0]
            .body
            .contains("instead: Use Letter"));
        db.decision_tool("a", "ask_user", question(false), &f, 0)
            .unwrap();
        let mut reply = answer(&["inside"], "");
        if let DecisionReply::Answer { parts, .. } = &mut reply {
            parts.insert("d".into(), "keep it small".into());
        }
        db.reply_decision(2, &reply, 1).unwrap();
        let sent = db.unsent_decisions().unwrap();
        assert!(sent[1].body.contains("About \"Dingo\": keep it small"));
        assert!(!sent[1].body.contains("Change course"));
    }

    #[test]
    fn only_alpha_can_try_two_ways() {
        let db = db();
        let f = Features::default();
        for run in ["a", "h"] {
            db.decision_tool(run, "ask_user", question(false), &f, 0)
                .unwrap();
        }
        let both = answer(&["helper", "inside"], "");
        db.reply_decision(1, &both, 1).unwrap();
        assert!(db.unsent_decisions().unwrap()[0]
            .body
            .contains("spawn_subagent"));
        assert!(db.reply_decision(2, &both, 1).is_err());
        assert_eq!(status(&db, "h"), "open");
    }

    #[test]
    fn a_question_that_cannot_be_drawn_or_compared_is_refused() {
        let db = db();
        let f = Features::default();
        let broken = [
            ("/recommended", json!("nope")),
            ("/options/1/id", json!("helper")),
            ("/options/1/outcomes", json!({"Size":"small"})),
            ("/options/0/parts", json!({"ghost":"x"})),
            ("/diagram/links/0/to", json!("ghost")),
            ("/title", json!("")),
        ];
        for (at, value) in broken {
            let mut q = question(true);
            *q.pointer_mut(at).unwrap() = value;
            assert!(
                db.decision_tool("a", "ask_user", q, &f, 0).is_err(),
                "{at} was accepted"
            );
        }
        assert!(db.waiting_decisions().unwrap().is_empty());
    }

    #[test]
    fn switched_off_parts_do_nothing() {
        let db = db();
        let mut f = Features::default();
        for id in [QUESTIONS, ASSUMPTIONS, FILES] {
            let change = json!({"id":id,"enabled":false});
            f.change(&serde_json::from_value(change).unwrap()).unwrap();
        }
        assert!(db
            .decision_tool("a", "ask_user", question(true), &f, 0)
            .is_err());
        db.decision_tool("a", "note_assumption", json!({"decided":"x"}), &f, 0)
            .unwrap();
        assert!(db.waiting_decisions().unwrap().is_empty());
        assert!(db.decision_hint("a", &f).is_none());
    }
}
