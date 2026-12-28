//! What the page and the terminal show of a private session. All names are invented, and no agent
//! runs: the database has what one would have left there.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use dingo_core::adapter::{AgentEvent, ProviderId};
use dingo_core::engine::{RunProgress, RunStatus};
use dingo_core::private_chat::UserText;
use dingo_core::private_workspace::columns::{self, Holds};
use dingo_core::private_workspace::names::{Answer, Answered};
use dingo_core::private_workspace::{KeySource, PrivateWorkspaces};
use dingo_core::server::ServerMessage;
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::tools::{enter_run_context, ToolRunContext};
use serde_json::{json, Value};

use crate::attach::{send_follow, AttachState, Names};
use crate::web::local_request;

const PERSON: &str = "Ayşe Karaduman";

struct Desk {
    base: PathBuf,
    store: SqliteStore,
    run: RunRecord,
    /// The pseudonym of [`PERSON`].
    code: String,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Desk {
    fn new() -> Self {
        Self::with_table(None)
    }

    /// A real folder that also has this table of companies and numbers.
    fn with_table(table: Option<&str>) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        let base = base.join(format!("dingo-pt-{}", dingo_core::store::now_ms()));
        let base = base.with_extension(crate::new_uuid_v4());
        for folder in ["data", "key", "real"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        let key = base.join("key/key");
        fs::write(&key, "0f".repeat(32)).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(base.join("real/notlar.md"), format!("{PERSON} aradı.\n")).unwrap();
        if let Some(table) = table {
            fs::write(base.join("real/liste.csv"), table).unwrap();
        }
        let data = base.join("data");
        let store = SqliteStore::open(&data.join("state.db")).unwrap();
        let all = PrivateWorkspaces::with_keys(&data, KeySource::File(key));
        let work = loop {
            let made = all.prepare("s1", &base.join("real")).unwrap();
            if made.ready {
                break made.work;
            }
            let tables = made.unconfirmed_tables().map(|one| one.place.clone());
            let tables: Vec<_> = tables.collect();
            if !tables.is_empty() {
                let real = base.join("real");
                all.confirm_headers(&made, &real, &tables).unwrap();
                continue;
            }
            let columns = made.open_columns().map(|column| columns::Answer {
                column: column.name.clone(),
                place: None,
                holds: match column.name.as_str() {
                    "Firma" => Holds::Company,
                    label => Holds::Kind(label.to_owned()),
                },
            });
            let columns: Vec<_> = columns.collect();
            all.answer_columns(&made, &columns).unwrap();
            let open = made.names.open.iter().map(|one| Answered {
                name: one.name.clone(),
                answer: match one.name == PERSON {
                    true => Answer::Person,
                    false => Answer::Harmless,
                },
            });
            all.answer_names(&made, &open.collect::<Vec<_>>()).unwrap();
        };
        let code = UserText::from(PERSON).accept(&data, &work).unwrap();
        let code = code.into_text();
        let run = json!({"id":"run-1","role_name":"alpha","project_root":work,"prompt":format!("{code} için yaz"),
            "provider":ProviderId::CLAUDE,"watchdog":null,"status":"running","merge_policy":"manual_approval",
            "input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"session_id":null,
            "compacted_context":null,"created_at_ms":1,"updated_at_ms":1,"summary":null,"error":null,
            "worktree_path":null,"branch_name":null,"base_branch":null});
        let run: RunRecord = serde_json::from_value(run).unwrap();
        store.insert_run(&run).unwrap();
        Self {
            base,
            store,
            run,
            code,
        }
    }

    fn data(&self) -> PathBuf {
        self.base.join("data")
    }

    fn say(&self, text: &str) {
        let seq = self.store.next_event_seq("run-1").unwrap();
        let text = text.to_owned();
        let event = AgentEvent::TextDelta { text };
        self.store
            .append_event("run-1", seq, "alpha", &event)
            .unwrap();
    }

    fn get(&self, path: &str) -> Value {
        local_request(&self.data(), "GET", path, None).unwrap()
    }

    /// Saves what the user has made of a file, as the page does.
    fn save(&self, shown: &str, text: &str, version: &Value) -> Result<Value, String> {
        let edit = json!({"text":text,"version":version});
        local_request(&self.data(), "POST", &file_path(shown), Some(&edit))
    }

    fn export(&self, file: &Path, real_names: bool) -> Result<(), String> {
        let file = Some(file.to_path_buf());
        crate::handle_replay(&self.data(), "run-1", file, real_names, None, true).map(|_| ())
    }

    fn check_store(&self) {
        for file in [
            "state.db",
            "state.db-wal",
            "inbox/run-1.json",
            "ui-state.json",
        ] {
            let bytes = fs::read(self.data().join(file)).unwrap_or_default();
            let name = "Karaduman".as_bytes();
            assert!(
                !bytes.windows(name.len()).any(|part| part == name),
                "{file}"
            );
        }
    }
}

fn text_of(events: &Value) -> String {
    let events = events["events"].as_array().unwrap().iter();
    let text = events.filter_map(|event| event["event"]["text"].as_str());
    text.collect()
}

#[test]
fn the_page_gets_the_real_names_and_the_store_does_not() {
    let desk = Desk::new();
    let (start, end) = desk.code.split_at(desk.code.len() - 1);
    desk.say("Bitti: ");
    desk.say(start);
    // The page asks while the agent is in the middle of a name.
    let seen = desk.get("/api/runs/run-1/events?after=-1");
    assert_eq!(text_of(&seen), "Bitti: ");
    desk.say(&format!("{end} hazır."));
    let last = seen["events"][0]["seq"].as_i64().unwrap();
    let next = desk.get(&format!("/api/runs/run-1/events?after={last}"));
    assert_eq!(text_of(&next), format!("{PERSON} hazır."));
    let all = desk.get("/api/runs/run-1/events");
    assert_eq!(text_of(&all), format!("Bitti: {PERSON} hazır."));
    // Each page on its own, from the end.
    let newest = desk.get("/api/runs/run-1/events?limit=1");
    let seq = newest["events"][0]["seq"].as_i64().unwrap();
    let older = desk.get(&format!("/api/runs/run-1/events?before={seq}"));
    assert_eq!(text_of(&older) + &text_of(&newest), text_of(&all));

    let runs = desk.get("/api/runs");
    let run = &runs["runs"][0];
    assert_eq!(run["prompt"], format!("{PERSON} için yaz"));
    assert_eq!(
        (&run["private"], &run["names_hidden"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(run["id"], "run-1");

    let steer = |text: &str| {
        let body = json!({ "body": text });
        let sent = local_request(&desk.data(), "POST", "/api/runs/run-1/steer", Some(&body));
        sent.unwrap()["left"].as_u64()
    };
    let whole = format!("{PERSON} de var");
    assert_eq!(steer(&whole), Some(0));
    assert_eq!(steer("Ayşe de var"), Some(1));
    let inbox = desk.get("/api/runs/run-1/inbox");
    assert_eq!(inbox["messages"][0]["body"], whole);
    desk.check_store();
}

fn file_path(shown: &str) -> String {
    let name: String = shown.bytes().map(|byte| format!("%{byte:02X}")).collect();
    format!("/api/runs/run-1/file?path={name}")
}

#[test]
fn a_file_is_edited_with_the_real_names_and_the_copy_gets_pseudonyms() {
    let desk = Desk::new();
    let code = &desk.code;
    let file = desk.run.project_root.join(format!("{code}.md"));
    let before = format!("{code}'e sor.\nTel: 12 / 7\n");
    fs::write(&file, &before).unwrap();
    let path = file_path(&format!("{PERSON}.md"));
    let save = |text: &str, version: &Value| {
        let edit = json!({"text":text,"version":version});
        local_request(&desk.data(), "POST", &path, Some(&edit))
    };
    let got = desk.get(&path);
    assert_eq!(got["text"], format!("{PERSON}'e sor.\nTel: 12 / 7\n"));
    assert_eq!(got["editable"], true);
    assert!(got["path"]
        .as_str()
        .unwrap()
        .ends_with(&format!("{PERSON}.md")));

    // What nobody touched stays as it was.
    let saved = save(got["text"].as_str().unwrap(), &got["version"]).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), before);

    let text = format!("{PERSON}'e sor.\nSonra {PERSON} arasın.\n");
    let saved = save(&text, &saved["version"]).unwrap();
    let masked = format!("{code}'e sor.\nSonra {code} arasın.\n");
    assert_eq!(fs::read_to_string(&file).unwrap(), masked);
    assert_eq!(saved["text"], text);
    assert!(saved["note"].as_str().unwrap().contains("your own folder"));
    let note = saved["note"].as_str().unwrap();
    assert!(note.ends_with("the agent can read a new one."), "{note}");

    // A name that nobody knows is no reason to refuse, and the page does not say that all is hidden.
    let text = format!("{text}Zerrin Bulut da gelsin.\n");
    let saved = save(&text, &saved["version"]).unwrap();
    let masked = format!("{masked}Zerrin Bulut da gelsin.\n");
    assert_eq!(fs::read_to_string(&file).unwrap(), masked);
    let note = saved["note"].as_str().unwrap();
    assert!(note.ends_with("the agent can read a new one."), "{note}");
    assert_eq!(desk.get(&path)["text"], text);

    // The agent was faster.
    fs::write(&file, "ajan yazdı, daha uzun bir metin\n").unwrap();
    let refused = save(PERSON, &saved["version"]).unwrap_err();
    assert!(refused.contains("changed meanwhile"), "{refused}");
    let now = fs::read_to_string(&file).unwrap();
    assert_eq!(now, "ajan yazdı, daha uzun bir metin\n");

    let original = fs::read_to_string(desk.base.join("real/notlar.md")).unwrap();
    assert_eq!(original, format!("{PERSON} aradı.\n"));
    desk.check_store();
}

/// The search for names leaves these open in a message, but the copy has pseudonyms for them.
const SHORT: &str = "Firma,Sicil\nLG,42\nHP,1250\n";

/// The pseudonyms of a row of [`SHORT`].
fn codes(desk: &Desk, row: usize) -> [String; 2] {
    let table = fs::read_to_string(desk.run.project_root.join("liste.csv")).unwrap();
    let row = table.lines().nth(row).unwrap().split(',');
    let codes: Vec<_> = row.map(str::to_owned).collect();
    codes.try_into().unwrap()
}

#[test]
fn an_edit_keeps_short_names_and_numbers_hidden() {
    let desk = Desk::with_table(Some(SHORT));
    let ([lg, s42], [hp, s1250]) = (codes(&desk, 1), codes(&desk, 2));
    let file = desk.run.project_root.join("plan.md");
    let before = format!("# Plan\n{lg}: {s42}\n{hp}: {s1250}\nson\n");
    fs::write(&file, &before).unwrap();
    let on_disk = || fs::read_to_string(&file).unwrap();
    let path = file_path("plan.md");

    let got = desk.get(&path);
    let shown = "# Plan\nLG: 42\nHP: 1250\nson\n";
    assert_eq!(got["text"], shown);
    let same = desk.save("plan.md", shown, &got["version"]).unwrap();
    assert_eq!(on_disk(), before);

    // Something else changes, then lines and values move and are there twice.
    let text = "# Yeni plan\nLG: 42\nHP: 1250\nson\n";
    let saved = desk.save("plan.md", text, &same["version"]).unwrap();
    assert_eq!(on_disk(), before.replace("# Plan", "# Yeni plan"));
    assert_eq!(saved["text"], text);
    let text = "HP: 1250\nson\nLG: 42\nLG: 42\n1250, 42, HP ve LG\n";
    let saved = desk.save("plan.md", text, &saved["version"]).unwrap();
    let masked =
        format!("{hp}: {s1250}\nson\n{lg}: {s42}\n{lg}: {s42}\n{s1250}, {s42}, {hp} ve {lg}\n");
    assert_eq!(on_disk(), masked);
    assert_eq!(saved["text"], text);

    // Opened again it is what the user wrote, and the next edit starts from there.
    let again = desk.get(&path);
    assert_eq!(
        (&again["text"], &again["version"]),
        (&saved["text"], &saved["version"])
    );
    let cut = desk.save("plan.md", "son\n", &again["version"]).unwrap();
    assert_eq!(on_disk(), "son\n");
    let back = desk
        .save("plan.md", "son\nLG: 1250\n", &cut["version"])
        .unwrap();
    assert_eq!(on_disk(), format!("son\n{lg}: {s1250}\n"));
    assert_eq!(back["text"], "son\nLG: 1250\n");
}

#[test]
fn an_edit_with_an_unclear_value_writes_nothing() {
    let desk = Desk::with_table(Some(SHORT));
    let [_, sicil] = codes(&desk, 1);
    let file = desk.run.project_root.join("plan.md");
    let before = format!("Sicil: {sicil}\nSayfa: 42\n");
    fs::write(&file, &before).unwrap();
    let got = desk.get(&file_path("plan.md"));
    let text = "Sicil: 42\nSayfa: 42\nToplam 42\n";
    let refused = desk.save("plan.md", text, &got["version"]).unwrap_err();
    assert!(
        refused.starts_with("The file was not changed. Lines 1, 2, 3 have a word or number"),
        "{refused}"
    );
    assert!(
        !refused.contains("42") && !refused.contains("Toplam"),
        "{refused}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    // The file is as the page knows it, so the user can go on with their text.
    let text = "Sicil: yok\nSayfa: 7\nToplam yok\n";
    desk.save("plan.md", text, &got["version"]).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), text);

    // The open number goes, and what is left looks like the start of the line.
    for (before, text) in [
        (format!("| Not | 42 | {sicil} |\n"), "| Not | 42 |\n"),
        (format!("Not 42\nNot x {sicil}\n"), "Not 42\nNot 42\n"),
        (format!("Not 42\nNot x {sicil}\n"), "Not 42\n"),
        // The open line goes, and the other two are joined across their line end.
        (format!("Not 42.Son\nNot x {sicil}\n.Son\n"), "Not 42.Son\n"),
        // More than one line between the hidden number and the rest goes too.
        (
            format!("Not 42.Son\nNot x {sicil}\nara\nbitti\n.Son\n"),
            "Not 42.Son\n",
        ),
        // Only the line end after the hidden number is deleted.
        (
            format!("Not 42.Son\nNot x {sicil}\n.Son\n"),
            "Not x 42.Son\n",
        ),
    ] {
        fs::write(&file, &before).unwrap();
        let version = desk.get(&file_path("plan.md"))["version"].clone();
        let refused = desk.save("plan.md", text, &version).unwrap_err();
        assert!(refused.contains("cannot tell which one"), "{refused}");
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }

    // The agent was faster. What it wrote stays, and nothing is masked by the older file.
    let version = desk.get(&file_path("plan.md"))["version"].clone();
    let newer = "ajan yazdı, daha uzun bir metin, başka satır yok\n";
    fs::write(&file, newer).unwrap();
    let refused = desk.save("plan.md", "LG 42\n", &version).unwrap_err();
    assert!(refused.contains("changed meanwhile"), "{refused}");
    assert_eq!(fs::read_to_string(&file).unwrap(), newer);
}

#[test]
fn an_ordinary_session_keeps_the_pseudonyms_that_it_shows() {
    let desk = Desk::with_table(Some(SHORT));
    let [lg, s42] = codes(&desk, 1);
    let mut run = desk.run.clone();
    run.id = "run-2".into();
    run.project_root = desk.base.clone();
    desk.store.insert_run(&run).unwrap();
    let file = desk.run.project_root.join("plan.md");
    let before = format!("{lg}: {s42}\n");
    fs::write(&file, &before).unwrap();
    let path = file_path(file.to_str().unwrap()).replace("run-1", "run-2");
    let seen = desk.get(&path);
    assert_eq!(seen["text"], before);
    let edit = json!({"text":format!("yeni\n{before}LG\n"),"version":seen["version"]});
    local_request(&desk.data(), "POST", &path, Some(&edit)).unwrap();
    let masked = format!("yeni\n{before}{lg}\n");
    assert_eq!(fs::read_to_string(&file).unwrap(), masked);
}

#[test]
fn an_edit_that_cannot_be_masked_writes_nothing() {
    let desk = Desk::new();
    let file = desk.run.project_root.join("plan.md");
    fs::write(&file, "plan\n").unwrap();
    let path = file_path("plan.md");
    let seen = desk.get(&path);
    assert_eq!(seen["editable"], true);
    let save = |text: String| {
        let edit = json!({"text":text,"version":seen["version"]});
        local_request(&desk.data(), "POST", &path, Some(&edit)).unwrap_err()
    };

    // The key of the vault may not get to the agent.
    let refused = save(format!("{PERSON} {}", "0f".repeat(32)));
    assert!(
        refused.starts_with("The file was not changed."),
        "{refused}"
    );
    assert!(
        !refused.contains("sent") && !refused.contains(PERSON),
        "{refused}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "plan\n");

    // Without the vault nobody can say what is a name.
    let vaults = desk.data().join("private-vault");
    fs::rename(&vaults, desk.base.join("away")).unwrap();
    assert_eq!(desk.get(&path)["editable"], false);
    let refused = save(PERSON.to_owned());
    assert!(refused.starts_with("The file was not changed"), "{refused}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "plan\n");
    let files = fs::read_dir(&desk.run.project_root).unwrap();
    let parts = files.filter(|file| {
        let name = file.as_ref().unwrap().file_name();
        name.to_string_lossy().ends_with(".part")
    });
    assert_eq!(parts.count(), 0);
}

#[test]
fn an_edit_never_reaches_the_file_of_the_user() {
    let desk = Desk::new();
    let original = desk.base.join("real/notlar.md");
    let before = fs::read_to_string(&original).unwrap();
    // An agent can make both, and name the file.
    let work = &desk.run.project_root;
    std::os::unix::fs::symlink(&original, work.join("link.md")).unwrap();
    fs::hard_link(&original, work.join("second.md")).unwrap();
    desk.say(&format!("Bak: {} ve link.md", original.display()));
    let version = crate::preview::version(&original);
    let edit = json!({"text":"değişti","version":version});
    let real = original.to_str().unwrap();
    for name in [real, "link.md", "../../../real/notlar.md"] {
        let refused = local_request(&desk.data(), "POST", &file_path(name), Some(&edit));
        assert!(refused.is_err(), "{name}");
        assert_eq!(fs::read_to_string(&original).unwrap(), before, "{name}");
    }
    // The second name gets a file of its own.
    let second = local_request(&desk.data(), "POST", &file_path("second.md"), Some(&edit));
    second.unwrap();
    assert_eq!(fs::read_to_string(&original).unwrap(), before);
}

#[test]
fn an_edit_from_an_ordinary_session_is_masked_in_a_copy_too() {
    let desk = Desk::new();
    let mut run = desk.run.clone();
    run.id = "run-2".into();
    run.project_root = desk.base.clone();
    desk.store.insert_run(&run).unwrap();
    let file = desk.run.project_root.join("plan.md");
    fs::write(&file, "plan\n").unwrap();
    let path = file_path(file.to_str().unwrap()).replace("run-1", "run-2");
    let seen = desk.get(&path);
    let edit = json!({"text":format!("{PERSON} gelsin\n"),"version":seen["version"]});
    local_request(&desk.data(), "POST", &path, Some(&edit)).unwrap();
    let masked = format!("{} gelsin\n", desk.code);
    assert_eq!(fs::read_to_string(&file).unwrap(), masked);
}

#[test]
fn a_retrospective_never_cuts_a_pseudonym_in_two() {
    let desk = Desk::new();
    let half = desk.code.chars().count() / 2;
    for pad in [240 - half, 239 - half, 238 - half] {
        let seq = desk.store.next_event_seq("run-1").unwrap();
        let output = format!("{} {}", "x".repeat(pad - 1), desk.code);
        let event = AgentEvent::ToolResult {
            name: "bash".into(),
            output,
            is_error: true,
        };
        desk.store
            .append_event("run-1", seq, "alpha", &event)
            .unwrap();
    }
    let got = desk.get("/api/runs/run-1/retrospective");
    let shown = got.to_string();
    let start: String = desk.code.chars().take(3).collect();
    assert!(!shown.contains(&start), "{shown}");
    let first: String = PERSON.chars().take(3).collect();
    let detail = got["proposal"]["issues"][0]["detail"].as_str().unwrap();
    assert!(detail.contains(&format!("x {first}")), "{detail}");
    let kept = local_request(
        &desk.data(),
        "POST",
        "/api/runs/run-1/retrospective/save",
        Some(&json!({})),
    );
    assert!(kept.unwrap_err().contains("private session"));
    desk.check_store();
}

#[test]
fn the_page_hears_of_results_and_can_try_again() {
    let desk = Desk::new();
    let try_again = || local_request(&desk.data(), "POST", "/api/runs/run-1/results", None);
    let working = try_again().unwrap_err();
    assert!(working.contains("still works"), "{working}");
    let done = RunStatus::Completed;
    desk.store
        .update_run_status("run-1", done, None, None)
        .unwrap();
    let file = format!("{}.md", desk.code);
    fs::write(desk.run.project_root.join(file), "x\n").unwrap();
    assert_eq!(desk.get("/api/runs/run-1/details")["results"], json!([]));
    try_again().unwrap();
    let results = &desk.get("/api/runs/run-1/details")["results"][0]["brought"];
    assert_eq!(results["state"], "back");
    assert_eq!(results["written"], json!([format!("{PERSON}.md")]));
    desk.check_store();
}

#[test]
fn the_terminal_gets_the_real_names_also_when_one_comes_in_two_pieces() {
    let desk = Desk::new();
    let mut names = Names::new(&desk.data());
    let runs = ServerMessage::Snapshot {
        runs: vec![desk.run.clone()],
        active_run_ids: Vec::new(),
    };
    let shown = serde_json::to_string(&names.shown(runs)).unwrap();
    assert!(shown.contains(&format!("{PERSON} için yaz")), "{shown}");

    let (start, end) = desk.code.split_at(desk.code.len() - 2);
    let mut out = String::new();
    let mut hear = |progress| {
        let run_id = "run-1".to_owned();
        for shown in names.shown(ServerMessage::Progress { run_id, progress }) {
            if let ServerMessage::Progress {
                progress:
                    RunProgress::Agent {
                        event: AgentEvent::TextDelta { text },
                        ..
                    },
                ..
            } = shown
            {
                out += &text;
            }
        }
    };
    for text in [start, end] {
        let (role, text) = ("alpha".to_owned(), text.to_owned());
        let event = AgentEvent::TextDelta { text };
        hear(RunProgress::Agent { role, event });
    }
    hear(RunProgress::StatusChanged {
        status: RunStatus::Completed,
        attempt: 1,
        max_attempts: 1,
    });
    assert_eq!(out, PERSON);
}

#[test]
fn the_terminal_keeps_what_was_typed_and_writes_none_of_it_to_the_disk() {
    let desk = Desk::new();
    let project = desk.base.join("real");
    let mut state = AttachState::new(project, ProviderId::CLAUDE).with_data_dir(desk.data());
    let (mut writer, reader) = dingo_core::transport::LocalStream::pair().unwrap();
    state.show_all_projects = true;
    let runs = ServerMessage::Snapshot {
        runs: vec![desk.run.clone()],
        active_run_ids: vec!["run-1".to_owned()],
    };
    state.apply_server_message(runs, &mut writer);
    state.queue_message("run-1", format!("{PERSON} sırada"));
    state.record_prompt_history(PERSON);
    state.input_buf.set_text(PERSON);
    state.persist_drafts();
    desk.check_store();
    assert!(!desk.data().join("prompt-history.jsonl").exists());

    state.input_buf.clear();
    state.active_run_ids.clear();
    assert!(send_follow(&mut state, "run-1", PERSON, &mut writer));
    let sent = BufReader::new(reader).lines().map(Result::unwrap);
    let sent = sent.map(|line| serde_json::from_str::<Value>(&line).unwrap());
    let id = { sent }.find_map(|sent| sent["req_id"].as_str().map(str::to_owned));
    let message = format!("{} x", dingo_core::private_chat::NOT_SENT);
    let refused = ServerMessage::Error { message };
    state.apply_reply(id.as_deref(), refused, &mut writer);
    assert_eq!(state.input_buf.as_str(), PERSON);
    state.persist_drafts();
    desk.check_store();
}

#[test]
fn an_ordinary_session_keeps_its_history_beside_a_private_one() {
    let desk = Desk::new();
    let mut open = desk.run.clone();
    (open.id, open.project_root) = ("run-2".to_owned(), desk.base.join("real"));
    let project = open.project_root.clone();
    let mut state = AttachState::new(project, ProviderId::CLAUDE).with_data_dir(desk.data());
    let (mut writer, _reader) = dingo_core::transport::LocalStream::pair().unwrap();
    let runs = ServerMessage::Snapshot {
        runs: vec![open, desk.run.clone()],
        active_run_ids: Vec::new(),
    };
    state.apply_server_message(runs, &mut writer);
    assert_eq!(state.selected_run_id().as_deref(), Some("run-2"));
    state.record_prompt_history("açık yazı");
    let history = desk.data().join("prompt-history.jsonl");
    assert!(fs::read_to_string(&history).unwrap().contains("açık yazı"));
    // Nobody can say for which of the two a lost note was.
    state.remember_note("kimin notu");
    assert!(!fs::read_to_string(&history).unwrap().contains("kimin notu"));
}

#[test]
fn a_replay_shows_the_names_and_an_export_does_not() {
    let desk = Desk::new();
    // The shortened line would end in the middle of the pseudonym.
    let start = "a".repeat(218 - desk.code.chars().count() + 1);
    desk.say(&format!("{} selam", desk.code));
    let ended = AgentEvent::Completed { summary: None };
    desk.store
        .append_event("run-1", 9, "alpha", &ended)
        .unwrap();
    desk.say(&format!("{start} {} son son son", desk.code));
    let replay = dingo_core::replay::replay_on_screen(&desk.store, &desk.data(), "run-1");
    let shown = serde_json::to_string(&replay.unwrap()).unwrap();
    assert!(shown.contains(&format!("{PERSON} selam")), "{shown}");
    assert!(!shown.contains("Kişi_"), "{shown}");
    let file = desk.base.join("replay.md");
    desk.export(&file, false).unwrap();
    let exported = fs::read_to_string(file).unwrap();
    assert!(exported.contains(&desk.code) && !exported.contains("Karaduman"));
}

#[test]
fn an_export_has_the_real_names_only_when_the_user_asks_for_them() {
    let desk = Desk::new();
    // One name in two pieces, as an agent says it.
    let (start, end) = desk.code.split_at(desk.code.len() - 2);
    desk.say(start);
    desk.say(&format!("{end} geldi"));
    for format in ["md", "json", "jsonl"] {
        let codes = desk.base.join(format!("codes.{format}"));
        desk.export(&codes, false).unwrap();
        let codes = fs::read_to_string(codes).unwrap();
        assert!(codes.contains(&format!("{} geldi", desk.code)), "{codes}");
        assert!(!codes.contains("Karaduman"), "{codes}");
        let names = desk.base.join(format!("names.{format}"));
        desk.export(&names, true).unwrap();
        let names = fs::read_to_string(names).unwrap();
        assert!(names.contains(&format!("{PERSON} geldi")), "{names}");
        assert!(names.contains(&format!("{PERSON} için yaz")), "{names}");
        assert!(!names.contains(&desk.code), "{names}");
    }
    desk.check_store();
}

#[test]
fn an_export_with_real_names_writes_nothing_when_it_cannot_or_may_not() {
    let desk = Desk::new();
    desk.say(&desk.code);
    // The agent reads there, also when a link leads to it.
    let work = &desk.run.project_root;
    let link = desk.base.join("link");
    std::os::unix::fs::symlink(work, &link).unwrap();
    for folder in [work, &link] {
        let file = folder.join("replay.md");
        let refused = desk.export(&file, true).unwrap_err();
        assert!(refused.contains("can read this place"), "{refused}");
        assert!(!file.exists());
    }

    fs::remove_file(desk.base.join("key/key")).unwrap();
    for format in ["md", "json", "jsonl"] {
        let file = desk.base.join(format!("new/names.{format}"));
        let refused = desk.export(&file, true).unwrap_err();
        assert!(refused.contains("Nothing was exported"), "{refused}");
        assert!(!refused.contains("Karaduman"), "{refused}");
        assert!(!desk.base.join("new").exists());
    }
    let on_screen = crate::handle_replay(&desk.data(), "run-1", None, true, None, true);
    assert!(on_screen.is_err());
    // The codes need no key.
    desk.export(&desk.base.join("codes.md"), false).unwrap();
}

#[test]
fn an_agent_gets_no_export_with_real_names() {
    let desk = Desk::new();
    desk.say(&desk.code);
    let file = desk.base.join("names.md");
    {
        let _run = enter_run_context(ToolRunContext {
            run_id: "run-2".to_owned(),
            data_dir: desk.data(),
            project_root: desk.base.join("real"),
            read_only: false,
            max_tool_calls: 1,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
            actor: dingo_core::actor::ActorContext::user(),
        });
        let refused = desk.export(&file, true).unwrap_err();
        assert!(refused.contains("An agent works here"), "{refused}");
        assert!(!file.exists());
        desk.export(&file, false).unwrap();
        assert!(!fs::read_to_string(&file).unwrap().contains("Karaduman"));
    }
    desk.export(&file, true).unwrap();
    assert!(fs::read_to_string(&file).unwrap().contains(PERSON));
}

#[test]
fn private_json_stream_keeps_the_original_code_even_across_chunks() {
    let desk = Desk::new();
    let view = crate::View::of(&desk.data(), &desk.run.project_root);
    assert_eq!(view.text(&desk.code).on_screen(), PERSON);
    let mut printer = crate::Printer::new(view, true);
    let (first, rest) = desk.code.split_at(desk.code.find('_').unwrap() + 1);
    for text in [first, rest] {
        printer.print(
            &desk.run.id,
            RunProgress::Agent {
                role: "alpha".into(),
                event: AgentEvent::TextDelta { text: text.into() },
            },
        );
    }
    assert_eq!(printer.json.unwrap().seq, 2);
    assert!(printer.live.finish().is_none());
}

#[test]
fn results_that_nobody_can_name_are_no_success() {
    let desk = Desk::new();
    let done = RunStatus::Completed;
    desk.store
        .update_run_status("run-1", done, None, None)
        .unwrap();
    let nothing_yet = crate::last_results(&desk.data(), &desk.run);
    assert!(nothing_yet.as_ref().unwrap_err().contains("no record"));
    assert_eq!(crate::code_with_results(0, &nothing_yet), 1);

    let file = desk.run.project_root.join(format!("{}.md", desk.code));
    fs::write(file, "Kişi_987 geldi\n").unwrap();
    fs::remove_file(desk.run.project_root.join("notlar.md")).unwrap();
    let ask = || crate::handle_results(&desk.data(), "run-1").unwrap();
    assert_eq!(ask(), std::process::ExitCode::SUCCESS);
    let results = crate::last_results(&desk.data(), &desk.run);
    assert_eq!(crate::code_with_results(0, &results), 0);
    let text = crate::results_text(results.as_ref().unwrap().as_ref().unwrap());
    let has = |start: &str, end: &str| {
        let mut lines = text.lines().map(str::trim);
        lines.any(|line| line.starts_with(start) && line.ends_with(end))
    };
    let shown = format!("{PERSON}.md");
    assert!(has(&shown, ""), "{text}");
    assert!(has("no real name is known for Kişi_987", &shown), "{text}");
    assert!(has("the agent deleted it", ": notlar.md"), "{text}");
    let line = crate::run_result_json(&desk.run, &[], &results, 0);
    assert_eq!(
        line["results"],
        json!({"state": "back", "counts": {
            "written": 1, "not_returned": 0, "unknown": 1, "deleted": 1, "changed_originals": 0
        }})
    );
    assert!(!line.to_string().contains(PERSON));
    let mut missing = results.unwrap().unwrap();
    missing.brought = crate::Brought::Missing { why: shown };
    let line = crate::run_result_json(&desk.run, &[], &Ok(Some(missing)), 1);
    assert_eq!(line["results"], json!({"state": "missing"}));

    // The files came back before, but without the key nobody can say which.
    fs::remove_file(desk.base.join("key/key")).unwrap();
    // An open vault stays until its file changes.
    for folder in fs::read_dir(desk.data().join("private-vault/folders")).unwrap() {
        let vault = fs::File::options()
            .append(true)
            .open(folder.unwrap().path().join("vault"));
        vault.unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    }
    assert_eq!(ask(), std::process::ExitCode::FAILURE);
    let results = crate::last_results(&desk.data(), &desk.run);
    assert_eq!(crate::code_with_results(0, &results), 1);
    assert_eq!(
        crate::code_with_results(4, &results),
        4,
        "a stopped run stays one"
    );
    let line = crate::run_result_json(&desk.run, &[], &results, 1);
    assert_eq!(line["results"], json!({"state": "unknown"}));

    let mut ordinary = desk.run.clone();
    ordinary.project_root = desk.base.join("real");
    assert_eq!(crate::last_results(&desk.data(), &ordinary), Ok(None));
}

#[test]
fn deleting_in_the_terminal_deletes_the_copy() {
    let desk = Desk::new();
    let done = RunStatus::Completed;
    desk.store
        .update_run_status("run-1", done, None, None)
        .unwrap();
    let _ = crate::handle_delete(&desk.data(), "run-1", true, false, true).unwrap();
    assert!(!Path::new(&desk.run.project_root).exists());
    assert!(desk.store.get_run("run-1").unwrap().is_none());
    assert!(desk.data().join("private-vault/folders").exists());
}
