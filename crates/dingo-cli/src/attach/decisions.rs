//! A question an agent asked the person with `ask_user`: its options, what each one changes,
//! and the answer. It stands where an approval stands and takes an answer under the same rules.
//!
//! Questions come from `/api/decisions`, and answers go there, as in the web interface.

use super::*;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decision {
    pub(crate) id: i64,
    pub(crate) run_id: String,
    owner: String,
    /// Nobody answered, and the agent went on with its own advice.
    pub(crate) assumed: bool,
    created_ms: i64,
    /// The person has written to the session since.
    said_since: bool,
    due_ms: Option<i64>,
    body: Value,
}

/// What waits above the message box.
pub(crate) enum Front<'a> {
    Approval(&'a ApprovalRequest),
    Question(&'a Decision),
    /// The question was answered elsewhere while the person wrote a note for it.
    Settled,
}

/// Questions of agents, and what the person did with them so far.
#[derive(Default)]
pub(crate) struct Questions {
    pub(crate) list: Vec<Decision>,
    /// The option the cursor is on, and its question.
    choice: Option<(i64, usize)>,
    /// The cursor moved, so the next frame has to show that option.
    pub(crate) follow: bool,
    notes: HashMap<i64, TextInput>,
    /// The question whose note stands in the message box.
    pub(crate) noting: Option<i64>,
    /// An answer is on its way.
    answering: Option<i64>,
    /// Put away in this window. Their own session still shows them.
    later: HashSet<i64>,
    /// Answered in this window. A list that was read before the answer still has them.
    settled: HashSet<i64>,
    loading: bool,
    /// Something happened since the list was read.
    pub(crate) stale: bool,
}

/// A row of the question: how far it is indented, and its text.
type Row = (usize, Vec<Span<'static>>);

fn one_line(value: &Value) -> String {
    let words = value.as_str().unwrap_or_default().split_whitespace();
    words.collect::<Vec<_>>().join(" ")
}

impl Decision {
    /// Reads the questions out of an answer of `/api/decisions`. Assumptions are left out.
    fn read(answer: &Value) -> Vec<Self> {
        let rows = answer["decisions"].as_array().map(Vec::as_slice);
        rows.unwrap_or_default()
            .iter()
            .filter(|row| row["kind"] == "question")
            .filter_map(|row| {
                let question = Self {
                    id: row["id"].as_i64()?,
                    run_id: row["run_id"].as_str()?.to_owned(),
                    owner: one_line(&row["owner"]["name"]),
                    assumed: row["status"] == "assumed",
                    created_ms: row["created_ms"].as_i64().unwrap_or(0),
                    said_since: row["said_since"] == true,
                    due_ms: row["due_ms"].as_i64(),
                    body: row["body"].clone(),
                };
                (!question.options().is_empty()).then_some(question)
            })
            .collect()
    }

    fn options(&self) -> &[Value] {
        let options = self.body["options"].as_array();
        options.map(Vec::as_slice).unwrap_or_default()
    }

    fn recommended(&self) -> usize {
        let wanted = |option: &Value| option["id"] == self.body["recommended"];
        self.options().iter().position(wanted).unwrap_or(0)
    }

    /// What happens when the person does not answer.
    fn without_answer(&self, who: &str) -> String {
        let advice = one_line(&self.options()[self.recommended()]["label"]);
        if self.assumed {
            return format!("{who} went on with “{advice}”. You can still change it.");
        }
        match self.due_ms {
            Some(due) => format!(
                "Without an answer {who} goes on with “{advice}” {}.",
                until(due / 1000)
            ),
            None if self.body["reversible"] == false => {
                format!("This cannot be taken back, so {who} waits until you answer.")
            }
            None => format!("{who} waits until you answer."),
        }
    }

    /// What `pick` means: its results and the places it touches. Where the recommended option
    /// differs, that stands next to it.
    fn effects(&self, pick: usize) -> Vec<Vec<Span<'static>>> {
        let (picked, advice) = (&self.options()[pick], &self.options()[self.recommended()]);
        let mut rows = Vec::new();
        let mut add = |name: String, value: String, other: String| {
            let mut spans = vec![
                Span::styled(format!("{name}: "), theme::ink(Ink::Mute)),
                Span::styled(value.clone(), theme::ink(Ink::Text)),
            ];
            if other != value {
                spans.push(Span::styled(
                    format!("   recommended: {other}"),
                    theme::ink(Ink::Mute),
                ));
            }
            rows.push(spans);
        };
        for (name, value) in picked["outcomes"].as_object().into_iter().flatten() {
            let other = one_line(&advice["outcomes"][name]);
            add(name.clone(), one_line(value), other);
        }
        for part in self.body["diagram"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let id = part["id"].as_str().unwrap_or_default();
            let used = |option: &Value| match one_line(&option["parts"][id]) {
                what if what.is_empty() => "not used".to_owned(),
                what => what,
            };
            if picked["parts"].get(id).is_some() || advice["parts"].get(id).is_some() {
                add(one_line(&part["label"]), used(picked), used(advice));
            }
        }
        rows
    }
}

impl AttachState {
    /// The session a run belongs to: itself, or the one that started its agents.
    fn session_of<'a>(&'a self, run_id: &'a str) -> &'a str {
        let mut id = run_id;
        // The limit stops a damaged record that is its own ancestor.
        for _ in 0..16 {
            match self.run(id).and_then(|run| run.parent_run_id.as_deref()) {
                Some(parent) => id = parent,
                None => break,
            }
        }
        id
    }

    fn is_open_session(&self, run_id: &str) -> bool {
        !self.new_session_draft
            && self
                .selected_run()
                .is_some_and(|run| self.session_of(&run.id) == self.session_of(run_id))
    }

    /// Whether the person went on writing in the session after `question`. What this window still
    /// holds or has just sent counts too, because Dingo learns of it later.
    fn went_on_after(&self, question: &Decision) -> bool {
        let run_id = &question.run_id;
        let waiting = self.queued.get(run_id).into_iter().flatten();
        let sent = self.unconfirmed.iter();
        let sent = sent.filter(|sent| sent.run_id.as_ref() == Some(run_id));
        question.said_since
            || waiting
                .chain(sent.map(|sent| &sent.message))
                .any(|message| message.written_ms > question.created_ms)
    }

    /// Questions this window shows, those of the open session first. One that no longer holds
    /// its agent up stays in its own session until the person writes there again, and then only
    /// on the page of what agents decided.
    fn shown_questions(&self) -> Vec<&Decision> {
        let all = &self.questions;
        let (mut own, others): (Vec<_>, Vec<_>) = all
            .list
            .iter()
            .partition(|question| self.is_open_session(&question.run_id));
        own.retain(|question| {
            !question.assumed || !(all.later.contains(&question.id) || self.went_on_after(question))
        });
        let others = others
            .into_iter()
            .filter(|question| !question.assumed && !all.later.contains(&question.id));
        own.into_iter().chain(others).collect()
    }

    /// What asks for an answer now. An approval comes first, because its agent stands still.
    pub(crate) fn front(&self) -> Option<Front<'_>> {
        if let Some(id) = self.questions.noting {
            let question = self.questions.list.iter().find(|q| q.id == id);
            return Some(question.map_or(Front::Settled, Front::Question));
        }
        if let Some(request) = self.pending_approvals.front() {
            return Some(Front::Approval(request));
        }
        self.shown_questions().first().copied().map(Front::Question)
    }

    /// Names what [`Self::front`] shows, while it is on screen. A question that stops waiting
    /// means something else.
    pub(crate) fn front_key(&self) -> Option<String> {
        if self.screen != Screen::Chat || self.login.is_some() || self.question.is_some() {
            return None;
        }
        Some(match self.front()? {
            Front::Approval(request) => request.request_id.clone(),
            Front::Question(q) => format!("question {} {}", q.id, q.assumed),
            Front::Settled => "settled".to_owned(),
        })
    }

    pub(crate) fn waits_for_answer(&self, run_id: &str) -> bool {
        self.pending_approvals.iter().any(|a| a.run_id == run_id)
            || self.open_questions().any(|id| id == run_id)
    }

    /// The runs whose question holds them up.
    pub(crate) fn open_questions(&self) -> impl Iterator<Item = &str> {
        let open = self.questions.list.iter().filter(|q| !q.assumed);
        open.map(|q| q.run_id.as_str())
    }

    fn choice(&self, question: &Decision) -> usize {
        match self.questions.choice {
            Some((id, pick)) if id == question.id => pick,
            _ => question.recommended(),
        }
    }

    fn note(&self, id: i64) -> &str {
        self.questions.notes.get(&id).map_or("", TextInput::as_str)
    }

    /// The note in the message box, while one is written.
    pub(crate) fn note_input(&mut self) -> Option<&mut TextInput> {
        let id = self.questions.noting?;
        Some(self.questions.notes.entry(id).or_default())
    }

    /// Whether Esc may put the question on screen away. In its own session an open question
    /// stays, and Esc stops the agent as always.
    pub(crate) fn can_put_away(&self, question: &Decision) -> bool {
        question.assumed || !self.is_open_session(&question.run_id)
    }

    /// Reads the questions again when there can be news: an agent works, a question is open, or
    /// the daemon said something.
    pub(crate) fn load_questions(&mut self) {
        let news = self.questions.stale
            || !self.active_run_ids.is_empty()
            || !self.questions.list.is_empty();
        if !news || self.questions.loading || self.data_dir.is_none() {
            return;
        }
        self.questions.stale = false;
        self.questions.loading = true;
        self.in_background(|ask| Loaded::Questions(ask(get("/api/decisions"))));
    }

    pub(crate) fn questions_loaded(&mut self, answer: Result<Value, String>) {
        self.questions.loading = false;
        // Without an answer the last list stays. The next round asks again.
        let Ok(answer) = answer else {
            return;
        };
        let mut list = Decision::read(&answer);
        list.retain(|question| !self.questions.settled.contains(&question.id));
        // The time that is left stands on screen.
        self.dirty |= list != self.questions.list || list.iter().any(|q| q.due_ms.is_some());
        self.questions.list = list;
        self.approval_changed();
    }

    /// What the person decided, as `/api/decisions` takes it.
    pub(crate) fn decision_reply(&self, question: &Decision) -> Value {
        let pick = self.choice(question);
        let note = self.note(question.id).trim();
        if question.assumed && pick == question.recommended() && note.is_empty() {
            return json!({"action": "accept"});
        }
        let option = &question.options()[pick]["id"];
        json!({"action": "answer", "options": [option], "note": note})
    }

    #[cfg(test)]
    pub(crate) fn answer_on_its_way(&self) -> bool {
        self.questions.answering.is_some()
    }

    fn send_reply(&mut self, question: &Decision) {
        let call = post(
            format!("/api/decisions/{}", question.id),
            self.decision_reply(question),
        );
        let id = question.id;
        self.questions.answering = Some(id);
        self.in_background(move |ask| Loaded::Answered(id, ask(call).map(|_| ())));
    }

    /// The question goes only when Dingo has the answer.
    pub(crate) fn question_answered(&mut self, id: i64, result: Result<(), String>) {
        self.questions.answering = None;
        self.questions.stale = true;
        match result {
            Ok(()) => {
                let question = self.questions.list.iter().find(|q| q.id == id);
                let stopped = question
                    .and_then(|question| self.run(&question.run_id))
                    .is_some_and(|run| {
                        matches!(run.status, RunStatus::Failed | RunStatus::Cancelled)
                    });
                self.questions.settled.insert(id);
                self.questions.list.retain(|question| question.id != id);
                self.questions.notes.remove(&id);
                self.questions.noting.take_if(|noting| *noting == id);
                let said = if stopped {
                    "Saved. This session has stopped. It gets the answer with your next message."
                } else {
                    "Answer sent"
                };
                self.set_banner(said.to_owned());
            }
            Err(error) => self.set_banner(format!("The answer was not sent: {error}")),
        }
        self.approval_changed();
    }

    /// Leaves the note. It stays with its question, or in the history if that is gone.
    pub(crate) fn close_note(&mut self) {
        let settled = matches!(self.front(), Some(Front::Settled));
        let Some(id) = self.questions.noting.take() else {
            return;
        };
        if settled {
            let note = self.questions.notes.remove(&id).unwrap_or_default();
            if !note.as_str().trim().is_empty() {
                self.remember_note(note.as_str());
                self.set_banner("↑ brings your note back".to_owned());
            }
        }
        self.approval_changed();
    }
}

/// Handles a key while the message box holds a note.
pub(crate) fn handle_note_key(key: KeyEvent, state: &mut AttachState) {
    let width = state.last_input_width as usize;
    let settled = matches!(state.front(), Some(Front::Settled));
    match key.code {
        KeyCode::Esc => state.close_note(),
        KeyCode::Enter if settled => state.close_note(),
        KeyCode::Enter => press_enter(state),
        _ => {
            let Some(input) = state.note_input() else {
                return;
            };
            if key.code == KeyCode::Backspace {
                input.backspace();
            } else if let Some(ch) = typed_char(&key) {
                input.insert_char(ch);
            } else {
                handle_text_edit(input, key, width);
            }
        }
    }
}

/// Handles a key of the question on screen. Returns `false` for a key that is not its own.
pub(crate) fn handle_decision_key(key: KeyEvent, state: &mut AttachState) -> bool {
    let Some(Front::Question(question)) = state.front() else {
        return false;
    };
    let (id, last) = (question.id, question.options().len() - 1);
    let pick = state.choice(question);
    let can_put_away = state.can_put_away(question);
    match key.code {
        KeyCode::Up | KeyCode::Down => {
            let next = if key.code == KeyCode::Down {
                (pick + 1).min(last)
            } else {
                pick.saturating_sub(1)
            };
            state.questions.choice = Some((id, next));
            state.questions.follow = next != pick;
            if next == 0 {
                // Above the first option stands the question itself.
                state.questions.follow = false;
                state.approval_scroll = 0;
            }
        }
        KeyCode::Left => state.approval_pick = 0,
        KeyCode::Right => state.approval_pick = 1,
        KeyCode::Enter if state.approval_pick == 1 => {
            if state.approval_is_live() && state.questions.answering.is_none() {
                state.questions.noting = Some(id);
                state.approval_pick = 0;
            }
        }
        KeyCode::Enter => press_enter(state),
        KeyCode::Esc if can_put_away => {
            state.questions.later.insert(id);
            state.approval_changed();
        }
        _ => return false,
    }
    true
}

/// Sends the answer. Until the end of the question was on screen it turns the page instead.
fn press_enter(state: &mut AttachState) {
    if !state.approval_is_live() || state.questions.answering.is_some() {
        return;
    }
    if state.approval_rest > 0 {
        state.approval_scroll += state.approval_rest.min(state.approval_page);
        state.approval_since = Some(Instant::now());
        return;
    }
    if let Some(Front::Question(question)) = state.front() {
        let question = question.clone();
        state.send_reply(&question);
    }
}

/// The question as the card above the message box shows it.
pub(crate) struct QuestionCard {
    pub(crate) title: String,
    pub(crate) rows: Vec<Row>,
    /// The row of the option the cursor is on.
    pub(crate) focus: usize,
    pub(crate) answers: &'static [&'static str],
    pub(crate) hint: &'static str,
    pub(crate) waiting: usize,
}

pub(crate) fn settled_card() -> QuestionCard {
    let text = |line: &'static str, ink| (0, vec![Span::styled(line, theme::ink(ink))]);
    QuestionCard {
        title: "This question is settled".to_owned(),
        rows: vec![
            text("It was answered somewhere else.", Ink::Text),
            text("Your note was not sent.", Ink::Soft),
        ],
        focus: 0,
        answers: &[],
        hint: "Enter close",
        waiting: 1,
    }
}

pub(crate) fn question_card(state: &AttachState, question: &Decision) -> QuestionCard {
    let (who, place) = asker(state, &question.run_id, &question.owner);
    let pick = state.choice(question);
    let plain = |line: String, ink| vec![Span::styled(line, theme::ink(ink))];
    let blank = || (0, Vec::new());
    let mut rows = vec![(
        0,
        vec![Span::styled(
            one_line(&question.body["title"]),
            theme::bold(Ink::Text),
        )],
    )];
    let detail = question.body["detail"].as_str().unwrap_or_default();
    for line in detail.lines().filter(|line| !line.trim().is_empty()) {
        rows.push((0, plain(line.replace('\t', "    "), Ink::Soft)));
    }
    rows.push(blank());
    let mut focus = 0;
    for (idx, option) in question.options().iter().enumerate() {
        let label = one_line(&option["label"]);
        let mut spans = if idx == pick {
            focus = rows.len();
            vec![Span::styled(format!("› {label}"), theme::bold(Ink::Accent))]
        } else {
            plain(format!("  {label}"), Ink::Text)
        };
        if idx == question.recommended() {
            spans.extend(plain("   recommended".to_owned(), Ink::Mute));
        }
        rows.push((0, spans));
        let summary = one_line(&option["summary"]);
        if !summary.is_empty() {
            rows.push((2, plain(summary, Ink::Mute)));
        }
    }
    let effects = question.effects(pick);
    if !effects.is_empty() {
        let label = one_line(&question.options()[pick]["label"]);
        rows.extend([blank(), (0, plain(format!("With “{label}”"), Ink::Soft))]);
        rows.extend(effects.into_iter().map(|spans| (2, spans)));
    }
    let note = state.note(question.id).trim();
    let noting = state.questions.noting.is_some();
    if !noting && !note.is_empty() {
        rows.extend([
            blank(),
            (
                0,
                plain(format!("Your note: {}", truncate(note, 200)), Ink::Soft),
            ),
        ]);
    }
    rows.extend([
        blank(),
        (0, plain(question.without_answer(&who), Ink::Mute)),
    ]);
    let sending = state.questions.answering == Some(question.id);
    let same = pick == question.recommended() && note.is_empty();
    let answers: &[&str] = match (question.assumed, same, note.is_empty()) {
        _ if sending || noting => &[],
        (true, true, _) => &["Keep it", "Add a note"],
        (true, false, true) => &["Change it", "Add a note"],
        (true, false, false) => &["Change it", "Edit note"],
        (false, _, true) => &["Send answer", "Add a note"],
        (false, _, false) => &["Send answer", "Edit note"],
    };
    let hint = if sending {
        "Sending the answer"
    } else if noting {
        "Enter sends the answer with your note   Esc back"
    } else if state.can_put_away(question) {
        "↑ ↓ choose   ← → Enter   Esc later"
    } else {
        "↑ ↓ choose   ← → Enter"
    };
    QuestionCard {
        title: if question.assumed {
            format!("{who} asked you, and went on{place}")
        } else {
            format!("{who} has a question for you{place}")
        },
        rows,
        focus,
        answers,
        hint,
        waiting: state.shown_questions().len(),
    }
}
