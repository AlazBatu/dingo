//! The pages beside the conversation: routines, bots, rooms, notes, skills and the rest.
//!
//! They ask the same questions as the web page ([`crate::web::local_request`]), so both show
//! the same data. Each page is a list; a row opens to its text, and a form asks for what is new.

use super::*;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    /// The list of all pages.
    Index,
    Decided,
    Routines,
    Bots,
    Rooms,
    Board,
    Memory,
    Skills,
    Workflows,
    Meetings,
    Costs,
    Settings,
}

impl PageKind {
    pub(crate) const ALL: [PageKind; 11] = [
        Self::Decided,
        Self::Routines,
        Self::Bots,
        Self::Rooms,
        Self::Board,
        Self::Memory,
        Self::Skills,
        Self::Workflows,
        Self::Meetings,
        Self::Costs,
        Self::Settings,
    ];

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Index => "Pages",
            Self::Decided => dingo_core::features::DECIDED,
            Self::Routines => "Routines",
            Self::Bots => "Bots",
            Self::Rooms => "Rooms",
            Self::Board => "Board",
            Self::Memory => "Memory",
            Self::Skills => "Skills",
            Self::Workflows => "Workflows",
            Self::Meetings => "Meetings",
            Self::Costs => "Costs",
            Self::Settings => "Settings",
        }
    }

    const fn about(self) -> &'static str {
        match self {
            Self::Index => "",
            Self::Decided => "What agents decided without asking you",
            Self::Routines => "Tasks that start by themselves",
            Self::Bots => "Agents with a name, a role and a character",
            Self::Rooms => "Several bots discuss one question",
            Self::Board => "Notes the agents of this session share",
            Self::Memory => "What Dingo knows about this project",
            Self::Skills => "Instructions the agents can use",
            Self::Workflows => "Tasks with fixed steps",
            Self::Meetings => "Transcripts of recorded meetings",
            Self::Costs => "What the models cost",
            Self::Settings => "Permissions, models and connections",
        }
    }

    pub(crate) const fn when_empty(self) -> &'static str {
        match self {
            Self::Decided => "Nothing here. What an agent decides on its own shows up here.",
            Self::Routines => "No routines yet. n adds a task that starts by itself.",
            Self::Rooms => "No rooms yet. n lets several bots discuss a question.",
            Self::Board => "Nothing on the board. Agents leave notes here for each other.",
            Self::Memory => "Nothing noted yet. n adds a note every agent reads.",
            Self::Skills => "No skills found. /learn makes one from a session.",
            Self::Meetings => "No meetings yet. The desktop app records them.",
            Self::Costs => "Nothing was spent yet.",
            _ => "Nothing here yet.",
        }
    }

    /// Reads the name after `/` in the message box.
    pub(crate) fn from_command(command: &str) -> Option<Self> {
        let name = command.strip_prefix('/')?;
        if name == "pages" {
            return Some(Self::Index);
        }
        Self::ALL
            .into_iter()
            .find(|page| page.title().eq_ignore_ascii_case(name))
    }

    /// Keys that act on this page beside ↑ ↓ Enter Esc, with what they do.
    const fn keys(self) -> &'static [(char, &'static str)] {
        match self {
            Self::Decided => &[('f', "fine"), ('c', "change")],
            Self::Routines => &[
                ('x', "delete"),
                ('p', "pause"),
                ('r', "run now"),
                ('e', "edit"),
                ('n', "new"),
            ],
            Self::Bots => &[
                ('x', "delete"),
                ('e', "edit"),
                ('n', "new"),
                ('s', "start session"),
            ],
            Self::Rooms => &[('n', "new")],
            Self::Board => &[('n', "add note")],
            Self::Memory => &[('x', "delete"), ('p', "pin"), ('e', "edit"), ('n', "new")],
            Self::Skills => &[('p', "pin"), ('o', "on or off")],
            _ => &[],
        }
    }
}

/// What Enter does with a row that has no text of its own.
#[derive(Debug, Clone, PartialEq)]
enum Open {
    /// Shows the row's text.
    Text,
    Page(PageKind),
    /// Puts a command into the message box.
    Command(String),
    Request(Call),
    /// Loads the text first.
    Load(String),
    Permissions,
    Connections,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Call {
    method: &'static str,
    path: String,
    body: Option<Value>,
}

pub(crate) fn get(path: impl Into<String>) -> Call {
    Call {
        method: "GET",
        path: path.into(),
        body: None,
    }
}

pub(crate) fn post(path: impl Into<String>, body: Value) -> Call {
    Call {
        method: "POST",
        path: path.into(),
        body: Some(body),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PageRow {
    pub(crate) id: String,
    /// Heading this row stands under.
    pub(crate) group: String,
    pub(crate) title: String,
    pub(crate) note: String,
    pub(crate) tone: Ink,
    /// Markdown shown when the row is open.
    pub(crate) text: String,
    open: Open,
    data: Value,
}

impl PageRow {
    fn new(id: impl Into<String>, title: impl Into<String>, note: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            group: String::new(),
            title: title.into(),
            note: note.into(),
            tone: Ink::Mute,
            text: String::new(),
            open: Open::Text,
            data: Value::Null,
        }
    }

    fn text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    fn open(mut self, open: Open) -> Self {
        self.open = open;
        self
    }

    fn group(mut self, group: impl Into<String>) -> Self {
        self.group = group.into();
        self
    }

    fn data(mut self, data: &Value) -> Self {
        self.data = data.clone();
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub(crate) label: &'static str,
    pub(crate) hint: &'static str,
    pub(crate) input: TextInput,
}

/// What a filled form becomes.
#[derive(Debug, Clone, PartialEq)]
enum Submit {
    Correction { id: String },
    Routine { id: Option<String> },
    Bot { existing: Value },
    Room,
    RoomMessage { id: String },
    BoardNote,
    Memory { id: Option<i64> },
}

#[derive(Debug, Clone)]
pub(crate) struct Form {
    pub(crate) title: String,
    pub(crate) fields: Vec<Field>,
    pub(crate) at: usize,
    pub(crate) error: String,
    submit: Submit,
}

fn field(label: &'static str, hint: &'static str, value: &str) -> Field {
    let mut input = TextInput::new();
    input.set_text(value);
    Field { label, hint, input }
}

pub(crate) enum Loaded {
    Rows(PageKind, Result<Vec<PageRow>, String>),
    Text(String, Result<String, String>),
    /// A change was made, or not.
    Done(PageKind, Result<(), String>),
    Questions(Result<Value, String>),
    /// A question of an agent was answered, or not.
    Answered(i64, Result<(), String>),
}

pub(crate) struct Page {
    pub(crate) kind: PageKind,
    /// `None` while it loads.
    pub(crate) rows: Option<Vec<PageRow>>,
    pub(crate) error: Option<String>,
    /// The row that is open.
    pub(crate) reading: Option<usize>,
    pub(crate) scroll: usize,
    pub(crate) form: Option<Form>,
    /// A deletion that waits for its second key press.
    pub(crate) deleting: Option<usize>,
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn string(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn list<'a>(value: &'a Value, name: &str) -> &'a [Value] {
    value
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

impl AttachState {
    pub(crate) fn open_page(&mut self, kind: PageKind) {
        self.page = Some(Page {
            kind,
            rows: None,
            error: None,
            reading: None,
            scroll: 0,
            form: None,
            deleting: None,
        });
        self.open_screen(Screen::Page);
        self.load_page();
    }

    /// Reads the open page again. What is on screen stays until the answer is there.
    pub(crate) fn load_page(&mut self) {
        let Some(kind) = self.page.as_ref().map(|page| page.kind) else {
            return;
        };
        if kind == PageKind::Index {
            let rows = PageKind::ALL
                .into_iter()
                .map(|page| {
                    PageRow::new(page.title(), page.title(), page.about()).open(Open::Page(page))
                })
                .collect();
            self.apply_loaded(Loaded::Rows(kind, Ok(rows)));
            return;
        }
        let root = self.project_root.display().to_string();
        let run_id = self.selected_run_id();
        let mode = self.permission_mode;
        self.in_background(move |ask| {
            Loaded::Rows(kind, load_rows(kind, &root, run_id.as_deref(), mode, ask))
        });
    }

    /// Runs `work` on its own thread, because a page may have to wait for a network answer.
    pub(crate) fn in_background(
        &self,
        work: impl FnOnce(&dyn Fn(Call) -> Result<Value, String>) -> Loaded + Send + 'static,
    ) {
        let Some(data_dir) = self.data_dir.clone() else {
            return;
        };
        let sender = self.page_link.0.clone();
        thread::spawn(move || {
            let ask = |call: Call| {
                crate::web::local_request(&data_dir, call.method, &call.path, call.body.as_ref())
            };
            let _ = sender.send(work(&ask));
        });
    }

    /// Takes the answers that arrived since the last frame.
    pub(crate) fn receive_pages(&mut self) {
        while let Ok(loaded) = self.page_link.1.try_recv() {
            self.apply_loaded(loaded);
        }
    }

    pub(crate) fn apply_loaded(&mut self, loaded: Loaded) {
        let loaded = match loaded {
            Loaded::Questions(answer) => return self.questions_loaded(answer),
            Loaded::Answered(id, result) => return self.question_answered(id, result),
            other => other,
        };
        self.dirty = true;
        let Some(page) = self.page.as_mut() else {
            return;
        };
        match loaded {
            Loaded::Rows(kind, result) if kind == page.kind => match result {
                Ok(rows) => {
                    // The same row stays open, wherever it stands now.
                    let open = page
                        .reading
                        .and_then(|idx| page.rows.as_ref()?.get(idx).map(|row| row.id.clone()));
                    page.reading = open.and_then(|id| rows.iter().position(|row| row.id == id));
                    page.rows = Some(rows);
                    page.error = None;
                }
                Err(error) => page.error = Some(error),
            },
            Loaded::Text(id, result) => {
                let row = page.rows.iter_mut().flatten().find(|row| row.id == id);
                if let Some(row) = row {
                    row.text = result.unwrap_or_else(|error| error);
                }
            }
            Loaded::Done(kind, result) if kind == page.kind => {
                match result {
                    Ok(()) => {
                        // A room keeps its message box open for the next message.
                        match page.form.as_mut() {
                            Some(form) if matches!(form.submit, Submit::RoomMessage { .. }) => {
                                form.fields[0].input.clear();
                                form.error.clear();
                            }
                            _ => page.form = None,
                        }
                    }
                    Err(error) => match page.form.as_mut() {
                        Some(form) => form.error = error,
                        None => self.banner = Some(error),
                    },
                }
                self.load_page();
            }
            _ => {}
        }
    }

    /// Makes a change, then reads the page again.
    fn change(&mut self, call: Call) {
        let Some(kind) = self.page.as_ref().map(|page| page.kind) else {
            return;
        };
        self.in_background(move |ask| Loaded::Done(kind, ask(call).map(|_| ())));
    }

    /// Reads a page again that changes by itself, such as a room in a discussion.
    pub(crate) fn refresh_live_page(&mut self) {
        let live = self.screen == Screen::Page
            && self.page.as_ref().is_some_and(|page| {
                page.kind == PageKind::Rooms
                    && page.reading.is_some_and(|idx| {
                        let row = page.rows.as_ref().and_then(|rows| rows.get(idx));
                        row.is_some_and(|row| row.data["status"] == "running")
                    })
            });
        if live {
            self.load_page();
        }
    }
}

type Ask<'a> = &'a dyn Fn(Call) -> Result<Value, String>;

fn load_rows(
    kind: PageKind,
    root: &str,
    run_id: Option<&str>,
    mode: PermissionMode,
    ask: Ask<'_>,
) -> Result<Vec<PageRow>, String> {
    let get = |path: String| {
        ask(Call {
            method: "GET",
            path,
            body: None,
        })
    };
    let project = format!("?project_root={}", encode(root));
    match kind {
        PageKind::Index => Ok(Vec::new()),
        PageKind::Decided => Ok(decided_rows(&get("/api/decisions".to_owned())?)),
        PageKind::Routines => Ok(routine_rows(&get("/api/routines".to_owned())?)),
        PageKind::Bots => Ok(bot_rows(&get("/api/bots".to_owned())?)),
        PageKind::Rooms => {
            let rooms = get("/api/rooms".to_owned())?;
            list(&rooms, "rooms")
                .iter()
                .map(|room| {
                    let id = string(room, "id");
                    let whole = get(format!("/api/rooms?id={}", encode(&id)))?;
                    Ok(room_row(&whole["room"]))
                })
                .collect()
        }
        PageKind::Board => {
            let run_id = run_id.ok_or("Open a session first. Each project has one board.")?;
            let board = get(format!("/api/board?run_id={}", encode(run_id)))?;
            Ok(board_rows(&board))
        }
        PageKind::Memory => Ok(memory_rows(&get(format!("/api/memory{project}"))?)),
        PageKind::Skills => Ok(skill_rows(&get(format!("/api/skills{project}"))?)),
        PageKind::Workflows => Ok(workflow_rows(&get(format!("/api/config{project}"))?)),
        PageKind::Meetings => Ok(meeting_rows(&get("/api/meetings".to_owned())?)),
        PageKind::Costs => Ok(cost_rows(&get("/api/costs".to_owned())?)),
        PageKind::Settings => {
            let config = get(format!("/api/config{project}"))?;
            let awake = get("/api/caffeinate".to_owned()).unwrap_or_default();
            let update = get("/api/update".to_owned()).unwrap_or_default();
            let mcp = get(format!("/api/mcp{project}")).unwrap_or_default();
            Ok(setting_rows(&config, &awake, &update, &mcp, mode))
        }
    }
}

/// Says a simple schedule in words. Anything else stays as it was written.
fn schedule_words(cron: &str) -> String {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = parts[..] else {
        return cron.to_owned();
    };
    let (Ok(m), "*", "*") = (minute.parse::<u8>(), day, month) else {
        return cron.to_owned();
    };
    if hour == "*" && weekday == "*" {
        return format!("every hour at minute {m}");
    }
    let Ok(h) = hour.parse::<u8>() else {
        return cron.to_owned();
    };
    let days = match weekday {
        "*" => "every day",
        "1-5" => "on weekdays",
        "0,6" | "6,0" => "on weekends",
        "0" | "7" => "on Sundays",
        "1" => "on Mondays",
        "2" => "on Tuesdays",
        "3" => "on Wednesdays",
        "4" => "on Thursdays",
        "5" => "on Fridays",
        "6" => "on Saturdays",
        _ => return cron.to_owned(),
    };
    format!("{days} at {h:02}:{m:02}")
}

/// `in 5 h`, for a time in seconds.
pub(crate) fn until(at: i64) -> String {
    let minutes = (at - dingo_core::store::now_ms() / 1000).max(0) / 60;
    match minutes {
        0 => "in a moment".to_owned(),
        1..=59 => format!("in {minutes} min"),
        60..=1439 => format!("in {} h", minutes / 60),
        1440..=2879 => "in 1 day".to_owned(),
        _ => format!("in {} days", minutes / 1440),
    }
}

pub(crate) fn decided_rows(value: &Value) -> Vec<PageRow> {
    let now = dingo_core::store::now_ms();
    list(value, "decisions")
        .iter()
        .filter(|item| item["kind"] == "assumption" || item["status"] == "assumed")
        .map(|item| {
            let body = &item["body"];
            if item["kind"] == "question" {
                return assumed_question_row(item, now);
            }
            let (decided, instead) = (string(body, "decided"), string(body, "instead"));
            let age = short_age(item["created_ms"].as_i64().unwrap_or(now), now);
            let who = match (body["by"].as_str(), body["found_by"].as_str()) {
                (Some(by), _) => by.to_owned(),
                (None, Some(finder)) => format!("Found by {finder}"),
                (None, None) => string(&item["owner"], "name"),
            };
            let mut text = format!("{decided}\n\n{}", string(body, "because"));
            if !instead.is_empty() {
                text.push_str(&format!("\n\n## The other way\n\n{instead}"));
            }
            PageRow::new(item["id"].to_string(), decided, format!("{who}, {age}"))
                .text(text)
                .data(body)
        })
        .collect()
}

/// A question nobody answered, so its agent took its own advice.
fn assumed_question_row(item: &Value, now: i64) -> PageRow {
    let body = &item["body"];
    let title = string(body, "title");
    let label = |option: &Value| string(option, "label");
    let options = list(body, "options");
    let taken = options.iter().find(|o| o["id"] == body["recommended"]);
    let who = string(&item["owner"], "name");
    let age = short_age(item["created_ms"].as_i64().unwrap_or(now), now);
    let mut text = format!(
        "{title}\n\n{}\n\n{who} went on with “{}”.\n\n## The options\n",
        string(body, "detail"),
        taken.map(label).unwrap_or_default()
    );
    for option in options {
        text.push_str(&format!("\n- {}", label(option)));
    }
    PageRow::new(item["id"].to_string(), title, format!("{who}, {age}"))
        .text(text)
        .data(body)
}

fn routine_rows(value: &Value) -> Vec<PageRow> {
    list(value, "routines")
        .iter()
        .map(|item| {
            let words = schedule_words(&string(item, "cron"));
            let next = item.get("next").and_then(Value::as_i64);
            let (note, tone) = match next {
                _ if item["queued"] == true => ("starts now".to_owned(), Ink::Accent),
                Some(at) => (format!("{words}, {}", until(at)), Ink::Mute),
                None => ("paused".to_owned(), Ink::Wait),
            };
            let mut text = format!(
                "{}\n\nRuns {words} with {}.",
                string(item, "prompt"),
                string(item, "bot")
            );
            let history = list(item, "history");
            if !history.is_empty() {
                text.push_str("\n\n## Last runs\n");
            }
            for run in history {
                let age = short_age(
                    run["started"].as_i64().unwrap_or(0) * 1000,
                    dingo_core::store::now_ms(),
                );
                let how = match (run["error"].as_str(), run["status"].as_str()) {
                    (Some(error), _) => error.to_owned(),
                    (None, Some("completed" | "ready_for_merge")) => "done".to_owned(),
                    (None, Some("cancelled")) => "stopped".to_owned(),
                    _ => "working".to_owned(),
                };
                text.push_str(&format!("\n- {age}: {how}"));
            }
            let mut row = PageRow::new(string(item, "id"), string(item, "name"), note)
                .text(text)
                .data(item);
            row.tone = tone;
            row
        })
        .collect()
}

fn bot_rows(value: &Value) -> Vec<PageRow> {
    list(value, "bots")
        .iter()
        .filter(|bot| bot["profile"]["archived"] != true)
        .map(|bot| {
            let profile = &bot["profile"];
            let role = dingo_core::role_display_name(&string(profile, "role"));
            let name = string(profile, "name");
            let model = string(&profile["routing"], "model");
            let note = match (role == name, model.is_empty()) {
                (true, true) => String::new(),
                (true, false) => model,
                (false, true) => role,
                (false, false) => format!("{role}, {model}"),
            };
            let soul = string(profile, "soul");
            let mut text = string(profile, "instructions");
            if !soul.is_empty() {
                text.push_str(&format!("\n\n## Character\n\n{soul}"));
            }
            PageRow::new(string(bot, "bot_id"), name, note)
                .text(text)
                .data(bot)
        })
        .collect()
}

fn room_row(room: &Value) -> PageRow {
    let members: Vec<String> = room["members"]
        .as_object()
        .map(|members| {
            members
                .values()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut text = String::new();
    for message in list(room, "messages") {
        let author = match message["sender"].as_str() {
            Some(bot) => room["members"][bot].as_str().unwrap_or(bot),
            None => "You",
        };
        let body = string(message, "body");
        text.push_str(&format!("## {author}\n\n{body}\n\n"));
    }
    if text.is_empty() {
        text = "Nobody has said anything yet. Write a message to all bots, or name one with @."
            .to_owned();
    }
    if let Some(error) = room["error"].as_str() {
        text.push_str(&format!("\nThe discussion stopped: {error}"));
    }
    let status = string(room, "status");
    let mut row = PageRow::new(string(room, "id"), string(room, "name"), members.join(", "))
        .text(text)
        .data(room);
    if status == "running" {
        row.tone = Ink::Accent;
        row.note = format!("{}, discussing", row.note);
    }
    row
}

fn board_rows(value: &Value) -> Vec<PageRow> {
    let now = dingo_core::store::now_ms();
    list(value, "entries")
        .iter()
        .map(|entry| {
            let body = string(entry, "body");
            let sender = entry["sender"].as_str().unwrap_or("You");
            let sender = dingo_core::role_display_name(sender);
            let who = match entry["recipient"].as_str() {
                Some(to) => format!("{sender} to {}", dingo_core::role_display_name(to)),
                None => sender,
            };
            let age = short_age(entry["created_ms"].as_i64().unwrap_or(now), now);
            let mut text = body.clone();
            if let Some(answer) = entry["answer"].as_str() {
                text.push_str(&format!("\n\n## Answer\n\n{answer}"));
            }
            let title = body.lines().next().unwrap_or_default().to_owned();
            PageRow::new(entry["id"].to_string(), title, format!("{who}, {age}")).text(text)
        })
        .collect()
}

fn memory_rows(value: &Value) -> Vec<PageRow> {
    let now = dingo_core::store::now_ms();
    list(value, "memories")
        .iter()
        .map(|note| {
            let age = short_age(note["updated_at_ms"].as_i64().unwrap_or(now), now);
            let group = match (note["pinned"] == true, note["source"].as_str()) {
                (true, _) => "Always read",
                (_, Some("human")) => "Your notes",
                _ => "Written by agents",
            };
            PageRow::new(note["id"].to_string(), string(note, "title"), age)
                .group(group)
                .text(string(note, "body"))
                .data(note)
        })
        .collect()
}

fn skill_rows(value: &Value) -> Vec<PageRow> {
    list(value, "skills")
        .iter()
        .map(|skill| {
            let name = string(skill, "name");
            let off = skill["disabled"] == true;
            let note = if off {
                "off".to_owned()
            } else if skill["pinned"] == true {
                "loaded first".to_owned()
            } else {
                String::new()
            };
            let mut data = skill.clone();
            data["lists"] = json!({"pinned": value["pinned"], "disabled": value["disabled"]});
            PageRow::new(name.clone(), name, note)
                .text(string(skill, "description"))
                .open(Open::Load(string(skill, "path")))
                .data(&data)
        })
        .collect()
}

fn workflow_rows(value: &Value) -> Vec<PageRow> {
    let default = string(value, "default_workflow");
    list(value, "workflows")
        .iter()
        .map(|flow| {
            let name = string(flow, "name");
            let note = if name == default {
                "used by default"
            } else {
                ""
            };
            let steps: Vec<String> = list(flow, "steps")
                .iter()
                .filter_map(Value::as_str)
                .map(|step| format!("- {step}"))
                .collect();
            let text = format!(
                "{}\n\n## Steps\n\n{}\n\nStart it with `/workflow {name}` and the task.",
                string(flow, "description"),
                steps.join("\n")
            );
            PageRow::new(name.clone(), name, note).text(text)
        })
        .collect()
}

fn meeting_rows(value: &Value) -> Vec<PageRow> {
    let now = dingo_core::store::now_ms();
    list(value, "recent_files")
        .iter()
        .map(|file| {
            let name = string(file, "name");
            let modified = file["modified"].as_i64().unwrap_or(0);
            // Seconds and milliseconds both occur in older versions.
            let modified = if modified < 100_000_000_000 {
                modified * 1000
            } else {
                modified
            };
            let path = format!("/api/meetings/file?name={}", encode(&name));
            PageRow::new(name, string(file, "title"), short_age(modified, now))
                .open(Open::Load(path))
        })
        .collect()
}

fn cost_rows(value: &Value) -> Vec<PageRow> {
    let line = |item: &Value| {
        let usd = item["estimated_usd"].as_f64().unwrap_or(0.0);
        let runs = item["runs"].as_u64().unwrap_or(0);
        format!(
            "{} tokens  {runs} {}  ${usd:.2}",
            fmt_tokens(item["total_tokens"].as_u64().unwrap_or(0)),
            if runs == 1 { "turn " } else { "turns" },
        )
    };
    let mut rows = Vec::new();
    let total = value["total_estimated_usd"].as_f64().unwrap_or(0.0);
    if total > 0.0 {
        let runs = value["total_runs"].as_u64().unwrap_or(0);
        let mut row = PageRow::new(
            "total",
            "Total, estimated from list prices",
            format!("{runs} turns  ${total:.2}"),
        );
        row.tone = Ink::Text;
        rows.push(row);
    }
    for (key, group) in [
        ("by_model", "Models"),
        ("by_project", "Projects"),
        ("by_agent", "Agents"),
    ] {
        for item in list(value, key) {
            let label = string(item, "label");
            let label = if key == "by_agent" {
                dingo_core::role_display_name(&label)
            } else {
                label
            };
            rows.push(PageRow::new(format!("{key}:{label}"), label, line(item)).group(group));
        }
    }
    rows
}

fn setting_rows(
    config: &Value,
    awake: &Value,
    update: &Value,
    mcp: &Value,
    mode: PermissionMode,
) -> Vec<PageRow> {
    let command = |text: &str| Open::Command(text.to_owned());
    let mut rows = vec![
        PageRow::new("permissions", "Agents", permission_words(mode))
            .group("Safety")
            .open(Open::Permissions),
        PageRow::new(
            "watchdog",
            "Review by Watchdog",
            "/watchdog on, off or a model",
        )
        .group("Safety")
        .open(command("/watchdog ")),
    ];
    for role in ["alpha", "hunter", "scout", "watchdog"] {
        let route = &config["role_routing"][role];
        let provider = string(route, "provider");
        let model = string(route, "model");
        let effort = string(route, "effort");
        let mut note = if model.is_empty() { provider } else { model };
        if !effort.is_empty() {
            note.push_str(&format!(", {effort}"));
        }
        rows.push(
            PageRow::new(role, dingo_core::role_display_name(role), note)
                .group("Models")
                .open(command(&format!("/model {role} "))),
        );
    }
    let ready = config["providers"]["ready_count"].as_u64().unwrap_or(0);
    rows.push(
        PageRow::new(
            "connections",
            "Sign in and API keys",
            format!("{ready} ready"),
        )
        .group("Connections")
        .open(Open::Connections),
    );
    let servers = list(mcp, "servers").len();
    rows.push(
        PageRow::new("mcp", "MCP servers", format!("{servers}"))
            .group("Connections")
            .open(command("/mcp")),
    );
    if awake["supported"] == true {
        let on = awake["active"] == true;
        let note = if on {
            "on, while this window is open"
        } else {
            "off"
        };
        let next = json!({"action": if on { "off" } else { "on" }});
        rows.push(
            PageRow::new("awake", "Keep this Mac awake", note)
                .group("This computer")
                .open(Open::Request(post("/api/caffeinate", next))),
        );
    }
    rows.push(
        PageRow::new("theme", "Colors", theme::current().name())
            .group("This computer")
            .open(command("/theme ")),
    );
    let version = string(update, "current");
    let note = if update["update_available"] == true {
        format!("{version}, {} is out", string(update, "latest"))
    } else {
        version
    };
    rows.push(
        PageRow::new("version", "Version", note)
            .group("This computer")
            .open(command("/doctor")),
    );
    rows
}

pub(crate) fn permission_words(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "work on their own",
        PermissionMode::Ask => "ask before they act",
        PermissionMode::ReadOnly => "change nothing",
    }
}

// ---------------------------------------------------------------- keys

pub(crate) fn handle_page_key(key: KeyEvent, state: &mut AttachState) {
    if state.page.as_ref().is_some_and(|page| page.form.is_some()) {
        handle_form_key(key, state);
        return;
    }
    let list_sel = state.list_sel;
    let Some(page) = state.page.as_mut() else {
        state.open_screen(Screen::Chat);
        return;
    };
    let count = page.rows.as_ref().map_or(0, Vec::len);
    let deleting = page.deleting.take();
    let reading = page.reading.is_some();
    match key.code {
        KeyCode::Esc if reading => {
            page.reading = None;
            page.scroll = 0;
        }
        KeyCode::Esc if page.kind == PageKind::Index => state.open_screen(Screen::Chat),
        KeyCode::Esc => state.open_page(PageKind::Index),
        KeyCode::Tab => state.open_screen(Screen::Sessions),
        KeyCode::Up if reading => page.scroll = page.scroll.saturating_sub(1),
        KeyCode::Down if reading => page.scroll += 1,
        KeyCode::PageUp if reading => page.scroll = page.scroll.saturating_sub(15),
        KeyCode::PageDown if reading => page.scroll += 15,
        KeyCode::Up => state.list_sel = list_sel.saturating_sub(1),
        KeyCode::Down => state.list_sel = (list_sel + 1).min(count.saturating_sub(1)),
        KeyCode::PageUp => state.list_sel = list_sel.saturating_sub(10),
        KeyCode::PageDown => state.list_sel = (list_sel + 10).min(count.saturating_sub(1)),
        KeyCode::Enter if !reading => open_page_row(state, list_sel),
        KeyCode::Char(ch) => {
            let known = page.kind.keys().iter().any(|(key, _)| *key == ch);
            if known {
                let idx = page.reading.unwrap_or(list_sel);
                page_action(state, ch, idx, deleting);
            }
        }
        _ => {}
    }
}

pub(crate) fn open_page_row(state: &mut AttachState, idx: usize) {
    let Some(page) = state.page.as_mut() else {
        return;
    };
    let Some(row) = page.rows.as_ref().and_then(|rows| rows.get(idx)).cloned() else {
        return;
    };
    match row.open {
        Open::Page(kind) => state.open_page(kind),
        Open::Command(command) => {
            state.write_command(&command);
        }
        Open::Request(call) => state.change(call),
        Open::Connections => open_login_modal(state),
        Open::Permissions => {
            let now = state.permission_mode;
            let pick = PERMISSION_CHOICES.iter().position(|mode| *mode == now);
            ask(state, Question::Permissions);
            state.question_pick = pick.unwrap_or(0);
        }
        Open::Load(from) => {
            page.reading = Some(idx);
            page.scroll = 0;
            let id = row.id;
            state.in_background(move |ask| {
                let text = if from.starts_with("/api/") {
                    ask(Call {
                        method: "GET",
                        path: from,
                        body: None,
                    })
                    .map(|file| string(&file, "content"))
                } else {
                    fs::read_to_string(&from).map_err(|err| err.to_string())
                };
                Loaded::Text(id, text)
            });
        }
        Open::Text if row.text.is_empty() => {}
        Open::Text => {
            page.reading = Some(idx);
            page.scroll = 0;
            if page.kind == PageKind::Rooms {
                page.form = Some(Form {
                    title: String::new(),
                    fields: vec![field("Message", "Write to everybody, or @name one bot", "")],
                    at: 0,
                    error: String::new(),
                    submit: Submit::RoomMessage { id: row.id },
                });
            }
        }
    }
}

fn page_action(state: &mut AttachState, key: char, idx: usize, deleting: Option<usize>) {
    let Some(page) = state.page.as_mut() else {
        return;
    };
    let kind = page.kind;
    let row = page.rows.as_ref().and_then(|rows| rows.get(idx)).cloned();
    if key == 'n' {
        page.reading = None;
        page.form = Some(new_form(kind, None));
        return;
    }
    let Some(row) = row else {
        return;
    };
    let data = &row.data;
    match (kind, key) {
        (PageKind::Decided, 'f') => {
            page.reading = None;
            let path = format!("/api/decisions/{}", row.id);
            state.change(post(path, json!({"action": "accept"})));
        }
        (PageKind::Decided, 'c') => {
            page.reading = None;
            let instead = string(data, "instead");
            page.form = Some(Form {
                title: row.title,
                fields: vec![field("Instead", "What should be different?", &instead)],
                at: 0,
                error: String::new(),
                submit: Submit::Correction { id: row.id },
            });
        }
        (_, 'e') => page.form = Some(new_form(kind, Some(data))),
        (_, 'x') if deleting != Some(idx) => page.deleting = Some(idx),
        (PageKind::Routines, 'x') => {
            page.reading = None;
            state.change(post(
                "/api/routines",
                json!({"action": "delete", "id": row.id}),
            ));
        }
        (PageKind::Bots, 'x') => {
            page.reading = None;
            let body = json!({"action": "delete", "id": row.id, "base": data["id"]});
            state.change(post("/api/bots", body));
        }
        (PageKind::Memory, 'x') => {
            page.reading = None;
            state.change(post(format!("/api/memory/{}/delete", row.id), json!({})));
        }
        (PageKind::Routines, 'p') => {
            let enabled = data["enabled"] != true;
            let body = json!({"action": "enable", "id": row.id, "enabled": enabled});
            state.change(post("/api/routines", body));
        }
        (PageKind::Routines, 'r') => {
            state.change(post(
                "/api/routines",
                json!({"action": "run", "id": row.id}),
            ));
            state.banner = Some("The routine starts now".to_owned());
        }
        (PageKind::Memory, 'p') => {
            let body = json!({"pinned": data["pinned"] != true});
            state.change(post(format!("/api/memory/{}/update", row.id), body));
        }
        (PageKind::Skills, 'p' | 'o') => {
            let name = json!(row.id);
            let (toggled, other) = if key == 'p' {
                ("pinned", "disabled")
            } else {
                ("disabled", "pinned")
            };
            let mut on = data["lists"][toggled]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut off = data["lists"][other].as_array().cloned().unwrap_or_default();
            if on.contains(&name) {
                on.retain(|item| *item != name);
            } else {
                // A skill cannot be loaded first and turned off.
                off.retain(|item| *item != name);
                on.push(name);
            }
            let mut body = json!({"project_root": state.project_root});
            body[toggled] = Value::Array(on);
            body[other] = Value::Array(off);
            state.change(post("/api/skills", body));
        }
        (PageKind::Bots, 's') => {
            state.open_new_session_draft();
            state.draft_bot = Some((row.id, row.title));
        }
        _ => {}
    }
}

fn new_form(kind: PageKind, data: Option<&Value>) -> Form {
    let value = |name: &str| data.map(|data| string(data, name)).unwrap_or_default();
    let (title, fields, submit) = match kind {
        PageKind::Routines => (
            "Routine",
            vec![
                field("Name", "Nightly tests", &value("name")),
                field("Task", "What should happen each time?", &value("prompt")),
                field(
                    "When",
                    "minute hour day month weekday, 0 3 * * * is every day at 03:00",
                    &value("cron"),
                ),
                field("Bot", "alpha", &value("bot")),
            ],
            Submit::Routine {
                id: data.map(|data| string(data, "id")),
            },
        ),
        PageKind::Bots => {
            let profile = data.map(|data| data["profile"].clone()).unwrap_or_default();
            (
                "Bot",
                vec![
                    field("Name", "Robin", &string(&profile, "name")),
                    field(
                        "Role",
                        "alpha, hunter, scout or watchdog",
                        &string(&profile, "role"),
                    ),
                    field(
                        "Task",
                        "What it should always do",
                        &string(&profile, "instructions"),
                    ),
                    field(
                        "Character",
                        "How it talks and decides",
                        &string(&profile, "soul"),
                    ),
                ],
                Submit::Bot {
                    existing: data.cloned().unwrap_or_default(),
                },
            )
        }
        PageKind::Rooms => (
            "Room",
            vec![
                field("Name", "Design review", ""),
                field("Bots", "alpha, scout, watchdog", ""),
            ],
            Submit::Room,
        ),
        PageKind::Board => (
            "Note",
            vec![field("Note", "What should the agents know?", "")],
            Submit::BoardNote,
        ),
        _ => (
            "Note",
            vec![
                field("Title", "Use pytest -q", &value("title")),
                field("Text", "Why, and what follows from it", &value("body")),
            ],
            Submit::Memory {
                id: data.and_then(|data| data["id"].as_i64()),
            },
        ),
    };
    let what = title.to_lowercase();
    Form {
        title: if data.is_some() {
            format!("Edit {what}")
        } else {
            format!("New {what}")
        },
        fields,
        at: 0,
        error: String::new(),
        submit,
    }
}

fn handle_form_key(key: KeyEvent, state: &mut AttachState) {
    let width = state.last_input_width as usize;
    let Some(page) = state.page.as_mut() else {
        return;
    };
    let Some(form) = page.form.as_mut() else {
        return;
    };
    let last = form.fields.len() - 1;
    let input = &mut form.fields[form.at].input;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => {
            page.form = None;
            page.reading = None;
        }
        // Behind a form stands a discussion, which scrolls from its end.
        KeyCode::PageUp => page.scroll += 15,
        KeyCode::PageDown => page.scroll = page.scroll.saturating_sub(15),
        KeyCode::BackTab => form.at = form.at.saturating_sub(1),
        KeyCode::Tab => form.at = (form.at + 1).min(last),
        KeyCode::Enter if alt => input.insert_char('\n'),
        KeyCode::Char('j') if ctrl => input.insert_char('\n'),
        KeyCode::Char('x') if ctrl => {
            if let Submit::RoomMessage { id } = &form.submit {
                let body = json!({"action": "stop", "id": id});
                state.change(post("/api/rooms", body));
            }
        }
        KeyCode::Enter if form.at < last => form.at += 1,
        KeyCode::Enter => submit_form(state),
        KeyCode::Backspace => {
            input.backspace();
        }
        KeyCode::Up if !input.move_line_up(width) => form.at = form.at.saturating_sub(1),
        KeyCode::Down if !input.move_line_down(width) => form.at = (form.at + 1).min(last),
        KeyCode::Up | KeyCode::Down => {}
        _ => match typed_char(&key) {
            Some(ch) => input.insert_char(ch),
            None => {
                handle_text_edit(input, key, width);
            }
        },
    }
}

fn submit_form(state: &mut AttachState) {
    let root = state.project_root.clone();
    let run_id = state.selected_run_id();
    let Some(form) = state.page.as_mut().and_then(|page| page.form.as_mut()) else {
        return;
    };
    match form_call(form, &root, run_id.as_deref()) {
        Ok(call) => {
            form.error.clear();
            state.change(call);
        }
        Err(error) => form.error = error,
    }
}

fn form_call(form: &Form, root: &Path, run_id: Option<&str>) -> Result<Call, String> {
    let text = |idx: usize| form.fields[idx].input.trim().to_owned();
    let needed = match form.submit {
        Submit::Bot { .. } | Submit::Memory { .. } => 1,
        Submit::Routine { .. } => 3,
        _ => form.fields.len(),
    };
    if let Some(empty) = (0..needed).find(|&idx| text(idx).is_empty()) {
        return Err(format!("{} is still empty", form.fields[empty].label));
    }
    Ok(match &form.submit {
        Submit::Correction { id } => post(
            format!("/api/decisions/{id}"),
            json!({"action": "answer", "note": text(0)}),
        ),
        Submit::Routine { id } => {
            if text(2).split_whitespace().count() != 5 {
                return Err("When needs five parts, for example 0 3 * * *".to_owned());
            }
            let bot = Some(text(3)).filter(|bot| !bot.is_empty());
            let spec = json!({
                "name": text(0),
                "prompt": text(1),
                "cron": text(2),
                "bot": bot.unwrap_or_else(|| "alpha".to_owned()),
            });
            let body = json!({"action": "save", "id": id, "project": root, "spec": spec});
            post("/api/routines", body)
        }
        Submit::Bot { existing } => {
            let name = text(0);
            let slug: String = name
                .to_lowercase()
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                .collect();
            let slug = slug.trim_matches('-').to_owned();
            let id = existing["bot_id"].as_str().map_or(slug, str::to_owned);
            if id.is_empty() {
                return Err("The name needs a letter from a to z or a digit".to_owned());
            }
            let role = Some(text(1)).filter(|role| !role.is_empty());
            let mut profile = existing["profile"].clone();
            if !profile.is_object() {
                profile = json!({});
            }
            profile["name"] = json!(name);
            profile["role"] = json!(role.unwrap_or_else(|| "hunter".to_owned()));
            profile["instructions"] = json!(text(2));
            profile["soul"] = json!(text(3));
            let body = json!({
                "action": "save",
                "id": id,
                "base": existing["id"],
                "profile": profile,
            });
            post("/api/bots", body)
        }
        Submit::Room => {
            let bots: Vec<String> = text(1)
                .split([',', ' '])
                .map(|bot| bot.trim_start_matches('@').to_lowercase())
                .filter(|bot| !bot.is_empty())
                .collect();
            let body =
                json!({"action": "create", "name": text(0), "project": root, "members": bots});
            post("/api/rooms", body)
        }
        Submit::RoomMessage { id } => {
            let body = json!({"action": "send", "id": id, "text": text(0), "reply": null});
            post("/api/rooms", body)
        }
        Submit::BoardNote => {
            let run_id = run_id.ok_or("Open a session first")?;
            post(
                format!("/api/board?run_id={}", encode(run_id)),
                json!({"body": text(0)}),
            )
        }
        Submit::Memory { id } => {
            let title = text(0);
            let body = Some(text(1)).filter(|body| !body.is_empty());
            let body = body.unwrap_or_else(|| title.clone());
            match id {
                Some(id) => post(
                    format!("/api/memory/{id}/update"),
                    json!({"title": title, "body": body}),
                ),
                None => post(
                    "/api/memory",
                    json!({"project_root": root, "title": title, "body": body}),
                ),
            }
        }
    })
}

/// Keys of the open page for the bottom row.
pub(crate) fn page_hints(page: &Page) -> Vec<(String, String)> {
    let hint = |key: &str, what: &str| (key.to_owned(), what.to_owned());
    if let Some(form) = &page.form {
        if matches!(form.submit, Submit::RoomMessage { .. }) {
            return vec![
                hint("Ctrl+X", "stop the discussion"),
                hint("PgUp", "scroll"),
                hint("Enter", "send"),
                hint("Esc", "back"),
            ];
        }
        let last = form.at + 1 == form.fields.len();
        return vec![
            hint("Ctrl+J", "new line"),
            hint("Enter", if last { "save" } else { "next" }),
            hint("Esc", "cancel"),
        ];
    }
    let has_rows = page.rows.as_ref().is_some_and(|rows| !rows.is_empty());
    let mut hints: Vec<_> = page
        .kind
        .keys()
        .iter()
        .filter(|(key, _)| has_rows || *key == 'n')
        .map(|(key, what)| (key.to_string(), (*what).to_owned()))
        .collect();
    if page.reading.is_some() {
        hints.push(hint("↑ ↓", "scroll"));
    } else if has_rows && page.kind != PageKind::Costs {
        hints.push(hint("Enter", "open"));
    }
    hints.push(hint("Esc", "back"));
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(value: Value, build: fn(&Value) -> Vec<PageRow>) -> Vec<PageRow> {
        build(&value)
    }

    #[test]
    fn schedules_read_like_a_sentence() {
        assert_eq!(schedule_words("0 3 * * *"), "every day at 03:00");
        assert_eq!(schedule_words("30 9 * * 1-5"), "on weekdays at 09:30");
        assert_eq!(schedule_words("5 * * * *"), "every hour at minute 5");
        assert_eq!(schedule_words("*/10 * * * *"), "*/10 * * * *");
        assert_eq!(schedule_words("nonsense"), "nonsense");
    }

    #[test]
    fn a_paused_routine_says_so() {
        let value = json!({"routines": [{"id": "1", "name": "Nightly", "cron": "0 3 * * *",
            "prompt": "Run the tests", "bot": "alpha", "enabled": false, "next": null,
            "history": [{"started": 1, "status": "completed", "error": null}]}]});
        let rows = rows(value, routine_rows);
        assert_eq!(rows[0].note, "paused");
        assert!(rows[0].text.contains("every day at 03:00"));
        assert!(rows[0].text.contains(": done"));
    }

    #[test]
    fn a_form_names_the_field_that_is_missing() {
        let mut form = new_form(PageKind::Routines, None);
        let root = Path::new("/tmp/p");
        assert_eq!(
            form_call(&form, root, None),
            Err("Name is still empty".to_owned())
        );
        for (idx, text) in ["Nightly", "Run the tests", "0 3 * * *"].iter().enumerate() {
            form.fields[idx].input.set_text(*text);
        }
        let call = form_call(&form, root, None).unwrap();
        let body = call.body.unwrap();
        assert_eq!(body["spec"]["bot"], "alpha");
        assert_eq!(body["id"], Value::Null);
    }

    #[test]
    fn editing_a_bot_keeps_what_the_form_does_not_show() {
        let bot = json!({"bot_id": "robin", "id": 7, "profile": {"name": "Robin",
            "role": "scout", "skills": ["a"], "instructions": "Read", "soul": ""}});
        let mut form = new_form(PageKind::Bots, Some(&bot));
        form.fields[2].input.set_text("Read twice");
        let body = form_call(&form, Path::new("/"), None)
            .unwrap()
            .body
            .unwrap();
        assert_eq!((&body["id"], &body["base"]), (&json!("robin"), &json!(7)));
        assert_eq!(body["profile"]["skills"], json!(["a"]));
        assert_eq!(body["profile"]["instructions"], "Read twice");
    }

    #[test]
    fn every_page_has_a_command() {
        for page in PageKind::ALL {
            let command = format!("/{}", page.title().to_lowercase());
            assert_eq!(PageKind::from_command(&command), Some(page));
        }
        assert_eq!(PageKind::from_command("/pages"), Some(PageKind::Index));
        assert_eq!(PageKind::from_command("/nothing"), None);
    }

    #[test]
    fn a_path_survives_the_query_string() {
        assert_eq!(encode("/a b/ç&"), "%2Fa%20b%2F%C3%A7%26");
    }
}
