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

use crate::attach::{send_follow, AttachState, Names, Waiting};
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
    assert_eq!(run["private_folder"], "real");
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
    assert!(send_follow(
        &mut state,
        "run-1",
        &Waiting::now(PERSON),
        &mut writer
    ));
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

/// A real folder and a data folder with a key, before anything is prepared.
struct PrepDesk {
    base: PathBuf,
    data: PathBuf,
    real: PathBuf,
}

impl Drop for PrepDesk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl PrepDesk {
    fn new(files: &[(&str, &str)]) -> Self {
        let id = crate::new_uuid_v4();
        let base = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("dp-{}-{}", std::process::id(), &id[..8]));
        for folder in ["data", "key", "real"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        let key = base.join("key/key");
        fs::write(&key, "0f".repeat(32)).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        for (name, text) in files {
            let path = base.join("real").join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, text).unwrap();
        }
        let data = base.join("data");
        let real = base.join("real");
        let _ = PrivateWorkspaces::with_keys(&data, KeySource::File(key));
        Self { base, data, real }
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        local_request(&self.data, "POST", path, Some(&body))
    }
}

fn has_name_in_data(folder: &Path, name: &[u8]) -> bool {
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|one| one.to_str()) == Some("private-vault") {
            continue;
        }
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            if has_name_in_data(&path, name) {
                return true;
            }
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap_or_default();
            if bytes.windows(name.len()).any(|part| part == name) {
                return true;
            }
        }
    }
    false
}

/// A daemon of the test that records Start requests and never runs an agent.
fn start_capturing_daemon(
    data_dir: &Path,
) -> std::sync::mpsc::Receiver<dingo_core::server::ClientRequest> {
    use std::io::{BufReader, Write as _};
    use std::sync::mpsc;
    use std::thread;

    use dingo_core::server::{
        socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, PROTOCOL_VERSION,
    };
    use dingo_core::transport::LocalListener;

    let sock = socket_path(data_dir);
    let _ = fs::remove_file(&sock);
    let listener = LocalListener::bind(&sock).expect("bind fake daemon");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || loop {
        let Ok(stream) = listener.accept() else {
            continue;
        };
        let tx = tx.clone();
        thread::spawn(move || {
            let Ok(read) = stream.try_clone() else {
                return;
            };
            let mut writer = stream;
            let reader = BufReader::new(read);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(env) = serde_json::from_str::<ClientEnvelope>(line.trim()) else {
                    continue;
                };
                let req_id = env.req_id.clone();
                let message = match env.request {
                    ClientRequest::Ping => ServerMessage::Pong,
                    ClientRequest::Start { .. } => {
                        let _ = tx.send(env.request);
                        ServerMessage::Started {
                            run_id: "run-private-1".into(),
                        }
                    }
                    _ => ServerMessage::Error {
                        message: "unsupported request".into(),
                    },
                };
                let out = ServerEnvelope {
                    req_id,
                    protocol_version: PROTOCOL_VERSION,
                    schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                    message,
                };
                if writeln!(writer, "{}", serde_json::to_string(&out).unwrap()).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
        });
    });
    rx
}

/// A daemon that passes each `Start` to the test and answers only when the test sends a reply.
struct ControlledDaemon {
    requests: std::sync::mpsc::Receiver<dingo_core::server::ClientRequest>,
    replies: std::sync::mpsc::Sender<ServerMessage>,
}

fn controlled_daemon(data_dir: &Path) -> ControlledDaemon {
    use std::io::{BufReader, Write as _};
    use std::sync::mpsc;
    use std::thread;

    use dingo_core::server::{
        socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, PROTOCOL_VERSION,
    };
    use dingo_core::transport::LocalListener;

    let sock = socket_path(data_dir);
    let _ = fs::remove_file(&sock);
    let listener = LocalListener::bind(&sock).expect("bind fake daemon");
    let (requests_tx, requests) = mpsc::channel();
    let (replies, replies_rx) = mpsc::channel::<ServerMessage>();
    let replies_rx = std::sync::Arc::new(std::sync::Mutex::new(replies_rx));
    thread::spawn(move || loop {
        let Ok(stream) = listener.accept() else {
            continue;
        };
        let tx = requests_tx.clone();
        let replies_rx = std::sync::Arc::clone(&replies_rx);
        thread::spawn(move || {
            let Ok(read) = stream.try_clone() else {
                return;
            };
            let mut writer = stream;
            let reader = BufReader::new(read);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(env) = serde_json::from_str::<ClientEnvelope>(line.trim()) else {
                    continue;
                };
                let req_id = env.req_id.clone();
                let message = match env.request {
                    ClientRequest::Ping => ServerMessage::Pong,
                    ClientRequest::Start { .. } => {
                        let _ = tx.send(env.request);
                        let waiting = replies_rx.lock().unwrap_or_else(|err| err.into_inner());
                        waiting.recv().unwrap_or_else(|_| ServerMessage::Error {
                            message: "test daemon gone".into(),
                        })
                    }
                    _ => ServerMessage::Error {
                        message: "unsupported request".into(),
                    },
                };
                let out = ServerEnvelope {
                    req_id,
                    protocol_version: PROTOCOL_VERSION,
                    schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                    message,
                };
                if writeln!(writer, "{}", serde_json::to_string(&out).unwrap()).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
        });
    });
    ControlledDaemon { requests, replies }
}

/// A daemon that passes each `Start` to the test and closes the socket without an answer.
fn lost_reply_daemon(
    data_dir: &Path,
) -> std::sync::mpsc::Receiver<dingo_core::server::ClientRequest> {
    use std::io::{BufReader, Write as _};
    use std::sync::mpsc;
    use std::thread;

    use dingo_core::server::{
        socket_path, ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, PROTOCOL_VERSION,
    };
    use dingo_core::transport::LocalListener;

    let sock = socket_path(data_dir);
    let _ = fs::remove_file(&sock);
    let listener = LocalListener::bind(&sock).expect("bind lost-reply daemon");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || loop {
        let Ok(stream) = listener.accept() else {
            continue;
        };
        let tx = tx.clone();
        thread::spawn(move || {
            let Ok(read) = stream.try_clone() else {
                return;
            };
            let mut writer = stream;
            let reader = BufReader::new(read);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(env) = serde_json::from_str::<ClientEnvelope>(line.trim()) else {
                    continue;
                };
                match env.request {
                    ClientRequest::Ping => {
                        let out = ServerEnvelope {
                            req_id: env.req_id.clone(),
                            protocol_version: PROTOCOL_VERSION,
                            schema_version: dingo_core::adapter::EVENT_SCHEMA_VERSION.to_owned(),
                            message: ServerMessage::Pong,
                        };
                        if writeln!(writer, "{}", serde_json::to_string(&out).unwrap()).is_err() {
                            break;
                        }
                        if writer.flush().is_err() {
                            break;
                        }
                    }
                    ClientRequest::Start { .. } => {
                        let _ = tx.send(env.request);
                        return;
                    }
                    _ => {}
                }
            }
        });
    });
    rx
}

fn private_start_body(session: &str, folder: &Path) -> Value {
    json!({
        "project_root": folder,
        "private_session": session,
        "prompt": "özetle",
        "provider": "claude",
    })
}

fn prepared_ready(desk: &PrepDesk) -> (String, PathBuf) {
    let prepared = desk
        .post("/api/private/prepare", json!({"folder": desk.real}))
        .unwrap();
    assert_eq!(prepared["ready"], true, "{prepared}");
    let session = prepared["session"].as_str().unwrap().to_owned();
    let work = PathBuf::from(prepared["work"].as_str().unwrap());
    (session, work)
}

#[test]
fn the_web_prepares_one_folder_answers_it_and_starts_only_when_ready() {
    let desk = PrepDesk::new(&[
        ("notlar.md", "Necdet Yılmaz aradı.\n"),
        (
            "liste.csv",
            "Yetkili,Tutar,Not\nZeynep Tuna,1250,iyi\nKaan Uslutürk,980,iyi\n",
        ),
        ("adsız.csv", "Selin Aksoy,Vestel\nDeniz Kaya,Arçelik\n"),
    ]);

    let first = desk
        .post("/api/private/prepare", json!({"folder": desk.real}))
        .unwrap();
    let session = first["session"].as_str().unwrap().to_owned();
    assert_eq!(first["ready"], false, "{first}");
    let work = PathBuf::from(first["work"].as_str().unwrap());
    assert!(work.starts_with(desk.data.join("private").join(&session)));

    let tables = first["unconfirmed_tables"].as_array().unwrap();
    let files: Vec<_> = tables
        .iter()
        .map(|one| one["place"]["file"].as_str().unwrap())
        .collect();
    assert!(files.contains(&"liste.csv"), "{files:?}");
    assert!(files.contains(&"adsız.csv"), "{files:?}");

    // A money column is suggested hidden, not answered for the user.
    let columns = first["columns"]["columns"].as_array().unwrap();
    let tutar = columns
        .iter()
        .find(|one| one["name"] == "Tutar")
        .expect("Tutar column");
    assert_eq!(tutar["guess"], "money");
    assert_eq!(tutar["default_holds"], "code");
    assert!(tutar["places"]
        .as_array()
        .unwrap()
        .iter()
        .all(|place| place["answer"].is_null()));
    // Nothing starts before the headers, columns and names are all answered.
    let start = |private: &str, folder: &Path| {
        desk.post(
            "/api/runs",
            json!({
                "project_root": folder,
                "private_session": private,
                "prompt": "özetle",
                "provider": "claude",
            }),
        )
    };
    let refused = start(&session, &desk.real).unwrap_err();
    assert!(refused.contains("not ready"), "{refused}");
    assert!(!refused.contains("Necdet"));

    let unknown = start("sahte-oturum", &desk.real).unwrap_err();
    assert!(unknown.contains("no private session"), "{unknown}");
    assert!(!desk
        .data
        .join("private-vault/sessions/sahte-oturum.json")
        .exists());

    let wrong = desk
        .post(
            "/api/private/headers",
            json!({"session": "sahte-oturum", "folder": desk.real, "tables": []}),
        )
        .unwrap_err();
    assert!(wrong.contains("no private session"), "{wrong}");
    assert!(!desk.data.join("private/sahte-oturum").exists());

    let bad_table = desk
        .post(
            "/api/private/headers",
            json!({
                "session": session,
                "folder": desk.real,
                "tables": [{"file": "yok.csv", "sheet": null}],
            }),
        )
        .unwrap_err();
    assert!(bad_table.contains("not there"), "{bad_table}");
    assert!(!bad_table.contains("Necdet"));

    let after_headers = desk
        .post(
            "/api/private/headers",
            json!({
                "session": session,
                "folder": desk.real,
                "tables": [{"file": "liste.csv", "sheet": null}],
            }),
        )
        .unwrap();
    assert_eq!(after_headers["ready"], false);
    let files: Vec<_> = after_headers["unconfirmed_tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["place"]["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["adsız.csv"]);

    let after_hidden = desk
        .post(
            "/api/private/hidden",
            json!({
                "session": session,
                "folder": desk.real,
                "tables": [{"file": "adsız.csv", "sheet": null}],
            }),
        )
        .unwrap();
    assert!(after_hidden["unconfirmed_tables"]
        .as_array()
        .unwrap()
        .is_empty());
    let open_columns: Vec<_> = after_hidden["open_columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one.as_str().unwrap().to_owned())
        .collect();
    assert!(
        open_columns.contains(&"Tutar".to_owned()),
        "{open_columns:?}"
    );
    assert!(
        !open_columns.contains(&"Selin".to_owned()),
        "{open_columns:?}"
    );

    // Blurring by multiplication is not offered for amounts.
    let blurred = desk
        .post(
            "/api/private/columns",
            json!({
                "session": session,
                "folder": desk.real,
                "answers": [{"column": "Tutar", "holds": "multiply"}],
            }),
        )
        .unwrap_err();
    assert!(blurred.contains("multiplication"), "{blurred}");
    assert!(!blurred.contains("1250"));

    let after_columns = desk
        .post(
            "/api/private/columns",
            json!({
                "session": session,
                "folder": desk.real,
                "answers": [
                    {"column": "Yetkili", "holds": "person"},
                    {"column": "Tutar", "holds": "code"},
                    {"column": "Not", "holds": "keep"},
                ],
            }),
        )
        .unwrap();
    assert_eq!(after_columns["ready"], false, "{after_columns}");
    let columns = after_columns["columns"]["columns"].as_array().unwrap();
    let tutar = columns.iter().find(|one| one["name"] == "Tutar").unwrap();
    assert!(tutar["places"]
        .as_array()
        .unwrap()
        .iter()
        .all(|place| place["answer"] == "code"));

    // The name list is still open, so starting stays refused.
    let refused = start(&session, &desk.real).unwrap_err();
    assert!(refused.contains("not ready"), "{refused}");

    let open = after_columns["names"]["open"].as_array().unwrap();
    let open_names: Vec<_> = open
        .iter()
        .map(|one| one["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        open_names.iter().any(|one| one == "Necdet Yılmaz"),
        "{open_names:?}"
    );
    let answers: Vec<_> = open
        .iter()
        .map(|one| {
            let name = one["name"].as_str().unwrap();
            let answer = match name {
                "Necdet Yılmaz" => "person",
                _ => "harmless",
            };
            json!({"name": name, "answer": answer})
        })
        .collect();
    let ready = desk
        .post(
            "/api/private/names",
            json!({"session": session, "folder": desk.real, "answers": answers}),
        )
        .unwrap();
    assert_eq!(ready["ready"], true, "{ready}");

    let notes = fs::read_to_string(work.join("notlar.md")).unwrap();
    assert!(
        !notes.contains("Necdet") && !notes.contains("Yılmaz"),
        "{notes}"
    );
    let list = fs::read_to_string(work.join("liste.csv")).unwrap();
    for hidden in ["Zeynep", "Tuna", "Kaan", "1250", "980"] {
        assert!(!list.contains(hidden), "{list}");
    }
    let hidden_table = fs::read_to_string(work.join("adsız.csv")).unwrap();
    for hidden in ["Selin", "Vestel", "Deniz", "Arçelik"] {
        assert!(!hidden_table.contains(hidden), "{hidden_table}");
    }

    // The name list and the answers stay out of the data folder except the vault.
    for name in [
        "Necdet",
        "Yılmaz",
        "Zeynep",
        "Tuna",
        "Kaan",
        "Uslutürk",
        "Selin",
        "Vestel",
        "Deniz",
        "Arçelik",
    ] {
        assert!(
            !has_name_in_data(&desk.data, name.as_bytes()),
            "{name} was written outside the vault"
        );
    }

    // Another folder is not the folder of this session.
    let other = desk.base.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("x.txt"), "x\n").unwrap();
    let wrong = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": other}),
        )
        .unwrap_err();
    assert!(wrong.contains("another folder"), "{wrong}");
    assert!(work.join("notlar.md").exists());
    let wrong_start = start(&session, &other).unwrap_err();
    assert!(wrong_start.contains("another folder"), "{wrong_start}");

    // Only Claude Code, and only with a daemon that gets the masked copy.
    let rx = start_capturing_daemon(&desk.data);
    let wrong_agent = desk
        .post(
            "/api/runs",
            json!({
                "project_root": desk.real,
                "private_session": session,
                "prompt": "özetle",
                "provider": "codex",
            }),
        )
        .unwrap_err();
    assert!(wrong_agent.contains("Claude Code"), "{wrong_agent}");
    assert!(rx.try_recv().is_err());

    let started = start(&session, &desk.real).unwrap();
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(started["run_id"], "run-private-1");
    match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work);
            assert_ne!(project_root, desk.real);
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

fn fake_run(id: &str, project_root: &Path) -> RunRecord {
    let run = json!({"id":id,"role_name":"alpha","project_root":project_root,"prompt":"x",
        "provider":ProviderId::CLAUDE,"watchdog":null,"status":"running","merge_policy":"manual_approval",
        "input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"session_id":null,
        "compacted_context":null,"created_at_ms":1,"updated_at_ms":1,"summary":null,"error":null,
        "worktree_path":null,"branch_name":null,"base_branch":null});
    serde_json::from_value(run).unwrap()
}

#[test]
fn a_started_session_keeps_its_copy_from_prepare_answers_delete_and_second_start() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    fs::write(work.join("notlar.md"), "kullanıcı düzenlemesi\n").unwrap();
    fs::write(work.join("ajan.md"), "ajan çıktısı\n").unwrap();

    // A real run record that works in the masked copy.
    let store = SqliteStore::open(&desk.data.join("state.db")).unwrap();
    store.insert_run(&fake_run("run-1", &work)).unwrap();

    let refused = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    for (path, body) in [
        (
            "/api/private/headers",
            json!({"session": session, "folder": desk.real, "tables": []}),
        ),
        (
            "/api/private/columns",
            json!({"session": session, "folder": desk.real, "answers": []}),
        ),
        (
            "/api/private/hidden",
            json!({"session": session, "folder": desk.real, "tables": []}),
        ),
        (
            "/api/private/names",
            json!({"session": session, "folder": desk.real, "answers": []}),
        ),
    ] {
        let refused = desk.post(path, body).unwrap_err();
        assert!(!refused.is_empty(), "{path}: {refused}");
    }

    let _rx = start_capturing_daemon(&desk.data);
    let refused = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    assert!(_rx.try_recv().is_err(), "a second start reached the daemon");

    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");

    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "kullanıcı düzenlemesi\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("ajan.md")).unwrap(),
        "ajan çıktısı\n"
    );
}

#[test]
fn a_start_in_progress_is_locked_and_a_failed_start_can_be_retried() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    let daemon = controlled_daemon(&desk.data);

    let data = desk.data.clone();
    let real = desk.real.clone();
    let first_session = session.clone();
    let first = std::thread::spawn(move || {
        local_request(
            &data,
            "POST",
            "/api/runs",
            Some(&private_start_body(&first_session, &real)),
        )
    });
    let request = daemon
        .requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    match request {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }

    // The copy already exists while the daemon has not accepted the start.
    fs::write(work.join("notlar.md"), "hazırlık sürerken\n").unwrap();
    fs::write(work.join("ajan.md"), "ajan çıktısı\n").unwrap();
    let refused = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post(
            "/api/private/headers",
            json!({"session": session, "folder": desk.real, "tables": []}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    assert!(daemon.requests.try_recv().is_err());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "hazırlık sürerken\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("ajan.md")).unwrap(),
        "ajan çıktısı\n"
    );

    // A failed start leaves the session free for a new preparation and a retry.
    daemon
        .replies
        .send(ServerMessage::Error {
            message: "sağlayıcı yok".into(),
        })
        .unwrap();
    let failed = first.join().unwrap().unwrap_err();
    assert!(failed.contains("sağlayıcı yok"), "{failed}");
    let again = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap();
    assert_eq!(again["ready"], true, "{again}");

    daemon
        .replies
        .send(ServerMessage::Started {
            run_id: "run-private-1".into(),
        })
        .unwrap();
    let started = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap();
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(started["run_id"], "run-private-1");
    let request = daemon
        .requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    match request {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }

    // Even without a run record, an accepted start keeps the user's work and agent output.
    fs::write(work.join("notlar.md"), "kullanıcı düzenlemesi\n").unwrap();
    fs::write(work.join("ajan.md"), "ajan çıktısı\n").unwrap();
    assert!(PrivateWorkspaces::new(&desk.data)
        .has_chat(&session)
        .unwrap());
    let refused = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post(
            "/api/private/headers",
            json!({"session": session, "folder": desk.real, "tables": []}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    let refused = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    assert!(daemon.requests.try_recv().is_err());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "kullanıcı düzenlemesi\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("ajan.md")).unwrap(),
        "ajan çıktısı\n"
    );
}

#[test]
fn a_prepared_session_can_be_deleted_until_a_chat_uses_it() {
    let desk = PrepDesk::new(&[("notlar.md", "Zeynep Tuna aradı.\n")]);
    let prepared = desk
        .post("/api/private/prepare", json!({"folder": desk.real}))
        .unwrap();
    let session = prepared["session"].as_str().unwrap().to_owned();
    let work = PathBuf::from(prepared["work"].as_str().unwrap());
    let original = fs::read_to_string(desk.real.join("notlar.md")).unwrap();

    let unknown = desk
        .post("/api/private/delete", json!({"session": "sahte-oturum"}))
        .unwrap_err();
    assert!(unknown.contains("no private session"), "{unknown}");
    assert!(work.exists());

    let store = SqliteStore::open(&desk.data.join("state.db")).unwrap();
    store.insert_run(&fake_run("run-p", &work)).unwrap();
    let used = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(used.contains("has a chat"), "{used}");
    assert!(work.exists());

    store.delete_run("run-p").unwrap();
    let deleted = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap();
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert!(deleted["stays"].as_str().unwrap().contains("masked copy"));
    assert!(!desk.data.join("private").join(&session).exists());
    assert!(!desk
        .data
        .join("private-vault/sessions")
        .join(format!("{session}.json"))
        .exists());
    assert_eq!(
        fs::read_to_string(desk.real.join("notlar.md")).unwrap(),
        original
    );
    assert!(desk.data.join("private-vault/folders").exists());
}

#[test]
fn attachments_are_refused_for_private_sessions() {
    let desk = Desk::new();
    let refused = local_request(
        &desk.data(),
        "POST",
        "/api/runs/run-1/attachments",
        Some(&json!("not an image")),
    )
    .unwrap_err();
    assert!(refused.contains("private session"), "{refused}");
    assert!(!refused.contains(PERSON));
    assert!(!desk.data().join("attachments/run-1").exists());

    for path in [
        "/api/attachments?private_session=any",
        "/api/attachments?private=1",
    ] {
        let refused = local_request(&desk.data(), "POST", path, None).unwrap_err();
        assert!(refused.contains("private session"), "{path}: {refused}");
        assert!(!desk.data().join("attachments/draft").exists());
    }
    let ordinary = local_request(
        &desk.data(),
        "POST",
        "/api/attachments",
        Some(&json!("not an image")),
    )
    .unwrap_err();
    assert!(!ordinary.contains("private session"), "{ordinary}");
}

#[test]
fn a_meeting_is_refused_for_private_sessions() {
    let desk = Desk::new();
    let meetings = desk.base.join("meetings");
    fs::create_dir_all(&meetings).unwrap();
    let line = format!("- **[00:01] {PERSON}:** Merhaba.\n");
    fs::write(meetings.join("short.md"), format!("# Kısa\n\n{line}")).unwrap();
    let long = format!("# Uzun\n\n{}", line.repeat(9_000));
    fs::write(meetings.join("long.md"), long).unwrap();
    let settings = json!({"output_dir": meetings});
    local_request(
        &desk.data(),
        "POST",
        "/api/meetings/settings",
        Some(&settings),
    )
    .unwrap();
    let ask = |name: &str, target: &str| {
        let path = format!("/api/meetings/file?name={name}.md&used=0&for={target}");
        local_request(&desk.data(), "GET", &path, None)
    };
    for name in ["short", "long"] {
        for target in ["run-1", "draft&private=1", "draft&private_session=any"] {
            let refused = ask(name, target).unwrap_err();
            assert!(refused.contains("private session"), "{target}: {refused}");
            assert!(!refused.contains(PERSON));
        }
    }
    assert!(!desk.data().join("attachments").exists());
    assert_ne!(ask("long", "draft").unwrap()["parts"], 0);
}

#[test]
fn a_private_start_with_the_parts_of_a_meeting_is_refused_and_can_go_out_without_them() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    let daemon = start_capturing_daemon(&desk.data);
    let mut body = private_start_body(&session, &desk.real);
    body["meeting_draft"] = json!(crate::new_uuid_v4());
    let refused = desk.post("/api/runs", body).unwrap_err();
    assert!(refused.contains("private session"), "{refused}");
    assert!(daemon.try_recv().is_err(), "the start reached the daemon");

    // The refusal does not count as a start.
    desk.post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap();
    let sent = daemon.recv_timeout(std::time::Duration::from_secs(5));
    match sent.unwrap() {
        dingo_core::server::ClientRequest::Start {
            project_root,
            meeting_draft,
            ..
        } => assert_eq!((project_root, meeting_draft), (work, None)),
        other => panic!("unexpected request: {other:?}"),
    }
}

#[test]
fn a_lost_start_answer_is_not_sent_again_and_keeps_the_copy() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);

    let daemon = lost_reply_daemon(&desk.data);
    let failed = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!failed.is_empty(), "{failed}");
    let first = daemon.try_recv().expect("one start reached the daemon");
    match first {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }
    assert!(
        daemon
            .recv_timeout(std::time::Duration::from_millis(300))
            .is_err(),
        "a second start was sent after the lost answer"
    );

    assert!(PrivateWorkspaces::new(&desk.data)
        .has_chat(&session)
        .unwrap());
    let refused = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    let refused = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    assert!(
        daemon
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "a retry reached the daemon"
    );
    assert!(work.exists());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "plan\n"
    );
    assert_eq!(
        fs::read_to_string(desk.real.join("notlar.md")).unwrap(),
        "plan\n"
    );
}

#[test]
fn a_start_timeout_keeps_the_copy_protected() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    let daemon = controlled_daemon(&desk.data);
    let body = private_start_body(&session, &desk.real).to_string();
    let (status, answer) =
        crate::web::api_start_run_wait(&desk.data, &body, std::time::Duration::from_millis(250));
    assert_eq!(status, 500, "{answer}");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("private copy is kept"), "{error}");
    let request = daemon
        .requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    match request {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }
    assert!(daemon.requests.try_recv().is_err());

    assert!(PrivateWorkspaces::new(&desk.data)
        .has_chat(&session)
        .unwrap());
    let refused = desk
        .post(
            "/api/private/prepare",
            json!({"session": session, "folder": desk.real}),
        )
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    assert!(work.exists());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "plan\n"
    );
}

#[test]
fn an_unconfirmed_start_answer_keeps_the_copy_protected() {
    use dingo_core::server::ServerMessage;

    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    let daemon = controlled_daemon(&desk.data);

    let data = desk.data.clone();
    let real = desk.real.clone();
    let first_session = session.clone();
    let first = std::thread::spawn(move || {
        local_request(
            &data,
            "POST",
            "/api/runs",
            Some(&private_start_body(&first_session, &real)),
        )
    });
    let request = daemon
        .requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    match request {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }
    fs::write(work.join("notlar.md"), "kullanıcı düzenlemesi\n").unwrap();
    daemon
        .replies
        .send(ServerMessage::Error {
            message: format!("{} within 5s", dingo_core::schedule::START_UNCONFIRMED),
        })
        .unwrap();
    let failed = first.join().unwrap().unwrap_err();
    assert!(
        failed.contains(dingo_core::schedule::START_UNCONFIRMED),
        "{failed}"
    );

    assert!(PrivateWorkspaces::new(&desk.data)
        .has_chat(&session)
        .unwrap());
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    let refused = desk
        .post("/api/runs", private_start_body(&session, &desk.real))
        .unwrap_err();
    assert!(!refused.is_empty(), "{refused}");
    assert!(daemon.requests.try_recv().is_err());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "kullanıcı düzenlemesi\n"
    );
}

#[test]
fn a_masked_copy_cannot_start_without_its_private_session() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (_session, work) = prepared_ready(&desk);
    let inside = work.join("alt");
    fs::create_dir_all(&inside).unwrap();
    fs::write(inside.join("x.txt"), "x\n").unwrap();
    let link = desk.base.join("link");
    std::os::unix::fs::symlink(&work, &link).unwrap();
    let daemon = start_capturing_daemon(&desk.data);
    for folder in [&work, &inside, &link] {
        let refused = desk
            .post(
                "/api/runs",
                json!({
                    "project_root": folder,
                    "prompt": "özetle",
                    "provider": "claude",
                }),
            )
            .unwrap_err();
        assert!(refused.contains("private session"), "{refused}");
        assert!(!refused.contains("notlar"), "{refused}");
        assert!(daemon.try_recv().is_err(), "{}", folder.display());
    }

    let ordinary = desk.base.join("ordinary");
    fs::create_dir_all(&ordinary).unwrap();
    fs::write(ordinary.join("x.txt"), "x\n").unwrap();
    let started = desk
        .post(
            "/api/runs",
            json!({
                "project_root": ordinary,
                "prompt": "özetle",
                "provider": "claude",
            }),
        )
        .unwrap();
    assert_eq!(started["ok"], true, "{started}");
    match daemon
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
    {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, ordinary)
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

#[test]
fn an_interrupted_prepare_delete_can_be_finished_and_spares_an_active_session() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    fs::write(work.join("ajan.md"), "ajan çıktısı\n").unwrap();
    let records = desk.data.join("private-vault/sessions");
    fs::remove_file(records.join(format!("{session}.json"))).unwrap();
    assert!(work.exists());

    let deleted = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap();
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert!(!work.exists());
    let unknown = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(unknown.contains("no private session"), "{unknown}");

    let (started, started_work) = prepared_ready(&desk);
    fs::remove_file(records.join(format!("{started}.json"))).unwrap();
    fs::write(records.join(format!("{started}.started")), b"").unwrap();
    let refused = desk
        .post("/api/private/delete", json!({"session": started}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    assert!(started_work.exists());

    let (busy, busy_work) = prepared_ready(&desk);
    fs::remove_file(records.join(format!("{busy}.json"))).unwrap();
    let store = SqliteStore::open(&desk.data.join("state.db")).unwrap();
    store
        .insert_run(&fake_run("run-active", &busy_work))
        .unwrap();
    let refused = desk
        .post("/api/private/delete", json!({"session": busy}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
    assert!(busy_work.exists());
}

#[test]
fn simultaneous_starts_send_one_start_and_keep_the_copy() {
    let desk = PrepDesk::new(&[("notlar.md", "plan\n")]);
    let (session, work) = prepared_ready(&desk);
    let daemon = controlled_daemon(&desk.data);

    let data1 = desk.data.clone();
    let real1 = desk.real.clone();
    let session1 = session.clone();
    let first = std::thread::spawn(move || {
        local_request(
            &data1,
            "POST",
            "/api/runs",
            Some(&private_start_body(&session1, &real1)),
        )
    });
    let data2 = desk.data.clone();
    let real2 = desk.real.clone();
    let session2 = session.clone();
    let second = std::thread::spawn(move || {
        local_request(
            &data2,
            "POST",
            "/api/runs",
            Some(&private_start_body(&session2, &real2)),
        )
    });
    let request = daemon
        .requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    match request {
        dingo_core::server::ClientRequest::Start { project_root, .. } => {
            assert_eq!(project_root, work)
        }
        other => panic!("unexpected request: {other:?}"),
    }
    fs::write(work.join("notlar.md"), "kullanıcı düzenlemesi\n").unwrap();
    daemon
        .replies
        .send(dingo_core::server::ServerMessage::Started {
            run_id: "run-private-1".into(),
        })
        .unwrap();
    let a = first.join().unwrap();
    let b = second.join().unwrap();
    let ok = [&a, &b].into_iter().filter(|result| result.is_ok()).count();
    assert_eq!(ok, 1, "{a:?} {b:?}");
    let error = [a, b].into_iter().find_map(Result::err).unwrap();
    assert!(error.contains("still working"), "{error}");
    assert!(daemon.requests.try_recv().is_err());
    assert_eq!(
        fs::read_to_string(work.join("notlar.md")).unwrap(),
        "kullanıcı düzenlemesi\n"
    );
    let refused = desk
        .post("/api/private/delete", json!({"session": session}))
        .unwrap_err();
    assert!(refused.contains("has a chat"), "{refused}");
}

#[cfg(target_os = "macos")]
fn start_private_session_for_added(desk: &PrepDesk) -> (String, PathBuf, String) {
    let prepared = desk
        .post("/api/private/prepare", json!({"folder": desk.real}))
        .unwrap();
    let session = prepared["session"].as_str().unwrap().to_owned();
    let open = prepared["names"]["open"].as_array().unwrap();
    let answers: Vec<_> = open
        .iter()
        .map(|one| {
            let name = one["name"].as_str().unwrap();
            json!({
                "name": name,
                "answer": if name == "Ayşe Yılmaz" { "person" } else { "harmless" }
            })
        })
        .collect();
    let ready = desk
        .post(
            "/api/private/names",
            json!({"session": session, "folder": desk.real, "answers": answers}),
        )
        .unwrap();
    assert_eq!(ready["ready"], true, "{ready}");
    let work = PathBuf::from(ready["work"].as_str().unwrap());
    let code = UserText::from("Ayşe Yılmaz")
        .accept(&desk.data, &work)
        .unwrap()
        .into_text();

    // Mark the session as started by recording a completed run in the masked copy.
    let store = SqliteStore::open(&desk.data.join("state.db")).unwrap();
    let run: RunRecord = serde_json::from_value(json!({
        "id": "run-added-1", "role_name": "alpha", "project_root": work, "prompt": "merhaba",
        "provider": ProviderId::CLAUDE, "watchdog": null, "status": "completed",
        "merge_policy": "manual_approval", "input_tokens": 0, "output_tokens": 0,
        "cache_read_tokens": 0, "cache_write_tokens": 0, "session_id": null,
        "compacted_context": null, "created_at_ms": 1, "updated_at_ms": 1, "summary": null,
        "error": null, "worktree_path": null, "branch_name": null, "base_branch": null
    }))
    .unwrap();
    store.insert_run(&run).unwrap();
    (session, work, code)
}

#[cfg(target_os = "macos")]
#[test]
fn private_added_endpoint_handles_ready_waiting_incomplete_and_mixed_states() {
    let desk = PrepDesk::new(&[("notlar.md", "Ayşe Yılmaz aradı.\n")]);
    let (session, work, code) = start_private_session_for_added(&desk);

    // Ready state (no new files).
    let empty = desk
        .post("/api/private/added", json!({"session": session}))
        .unwrap();
    assert_eq!(empty["state"], "ready");
    assert!(empty.get("ready").is_none(), "{empty}");
    assert!(empty["pending_version"].is_null());

    // Mixed state: one ready, one waiting, one colliding (not added).
    fs::create_dir_all(desk.real.join("notlar")).unwrap();
    fs::write(desk.real.join("notlar/notlar.md"), "Ayşe Yılmaz aradı.\n").unwrap();
    fs::write(desk.real.join("sorulu.md"), "Caner Demir aradı.\n").unwrap();
    fs::write(work.join("cakisan.md"), "ajanın dosyası\n").unwrap();
    fs::write(desk.real.join("cakisan.md"), "yeni dosya\n").unwrap();

    let first = desk
        .post("/api/private/added", json!({"session": session}))
        .unwrap();
    assert_eq!(first["state"], "waiting", "{first}");
    assert!(first.get("ready").is_none(), "{first}");
    assert_eq!(first["added"], json!(["notlar/notlar.md"]));
    assert_eq!(first["waiting"], json!(["sorulu.md"]));
    assert_eq!(first["not_added"].as_array().unwrap().len(), 1);
    assert_eq!(first["not_added"][0][0], "cakisan.md");
    assert!(!first["not_added"][0][1].as_str().unwrap().is_empty());
    let version = first["pending_version"].as_str().unwrap().to_owned();
    assert!(work.join("notlar/notlar.md").exists());
    assert!(!work.join("sorulu.md").exists());
    assert!(fs::read_to_string(work.join("notlar/notlar.md"))
        .unwrap()
        .contains(&code));

    // Answer the waiting file with the matching `pending_version`: now `incomplete` because
    // `cakisan.md` still could not be added.
    let open = first["pending"]["names"]["open"].as_array().unwrap();
    let answers: Vec<_> = open
        .iter()
        .map(|one| {
            let name = one["name"].as_str().unwrap();
            json!({
                "name": name,
                "answer": if name == "Caner Demir" { "person" } else { "harmless" }
            })
        })
        .collect();
    let answered = desk
        .post(
            "/api/private/names",
            json!({
                "session": session,
                "folder": desk.real,
                "answers": answers,
                "pending_version": version,
            }),
        )
        .unwrap();
    assert_eq!(answered["state"], "incomplete", "{answered}");
    assert!(answered.get("ready").is_none(), "{answered}");
    assert_eq!(answered["added"], json!(["sorulu.md"]));
    assert_eq!(answered["waiting"], json!([]));
    assert!(answered["pending"].is_null());
    assert!(answered["pending_version"].is_null());
    assert_eq!(answered["not_added"].as_array().unwrap().len(), 1);
    assert_eq!(answered["not_added"][0][0], "cakisan.md");
    let masked = fs::read_to_string(work.join("sorulu.md")).unwrap();
    assert!(masked.contains("Kişi_"), "{masked}");
    assert!(!masked.contains("Caner"), "{masked}");
}

#[cfg(target_os = "macos")]
#[test]
fn stale_waiting_answer_is_refused_without_names_and_the_new_questions_are_fetched() {
    let desk = PrepDesk::new(&[("notlar.md", "Ayşe Yılmaz aradı.\n")]);
    let (session, _work, _code) = start_private_session_for_added(&desk);

    fs::write(desk.real.join("ek.csv"), "Sorumlu,Puan\nAyşe Yılmaz,9\n").unwrap();
    fs::write(desk.real.join("mektup.md"), "Caner Demir aradı.\n").unwrap();

    let first = desk
        .post("/api/private/added", json!({"session": session}))
        .unwrap();
    assert_eq!(first["state"], "waiting");
    let old_version = first["pending_version"].as_str().unwrap().to_owned();
    let tables: Vec<_> = first["pending"]["unconfirmed_tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["place"].clone())
        .collect();
    assert_eq!(tables.len(), 1);

    // Change the waiting CSV before answering so the user never saw the new header.
    fs::write(
        desk.real.join("ek.csv"),
        "YeniBaslik,Tutar\nAyşe Yılmaz,10\n",
    )
    .unwrap();

    let vault_dir = fs::read_dir(desk.data.join("private-vault/folders"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let rules_before = fs::read(vault_dir.join("rules.toml")).ok();
    let settings_before = fs::read(vault_dir.join("settings.json")).ok();
    let vault_before = fs::read(vault_dir.join("vault")).unwrap();

    let requests = [
        (
            "/api/private/headers",
            json!({"session": session, "folder": desk.real, "tables": tables, "pending_version": old_version}),
        ),
        (
            "/api/private/headers",
            json!({"session": session, "folder": desk.real, "tables": tables}),
        ),
        (
            "/api/private/hidden",
            json!({"session": session, "folder": desk.real, "tables": tables, "pending_version": old_version}),
        ),
        (
            "/api/private/columns",
            json!({
                "session": session,
                "folder": desk.real,
                "answers": [{"column": "Sorumlu", "holds": "person"}],
                "pending_version": old_version,
            }),
        ),
        (
            "/api/private/names",
            json!({
                "session": session,
                "folder": desk.real,
                "answers": [{"name": "Caner Demir", "answer": "person"}],
                "pending_version": old_version,
            }),
        ),
    ];

    for (path, body) in requests {
        let (status, reply) =
            crate::web::local_request_raw(&desk.data, "POST", path, Some(&body)).unwrap();
        assert_eq!(status, 409, "{path}: {reply}");
        let mut keys: Vec<_> = reply.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["code", "error"], "{path}: {reply}");
        assert_eq!(reply["code"], "questions_changed", "{path}");
        let text = reply.to_string();
        for name in [
            "ek.csv",
            "mektup",
            "Sorumlu",
            "YeniBaslik",
            "Caner",
            "Demir",
            "Ayşe",
        ] {
            assert!(!text.contains(name), "{path}: {text}");
        }
    }

    assert_eq!(fs::read(vault_dir.join("rules.toml")).ok(), rules_before);
    assert_eq!(
        fs::read(vault_dir.join("settings.json")).ok(),
        settings_before
    );
    assert_eq!(fs::read(vault_dir.join("vault")).unwrap(), vault_before);

    // The page reads the new questions, and an answer to those is taken.
    let fresh = desk
        .post("/api/private/added", json!({"session": session}))
        .unwrap();
    assert_eq!(fresh["state"], "waiting");
    let version = fresh["pending_version"].as_str().unwrap();
    assert_ne!(version, old_version);
    assert!(fresh["pending"].to_string().contains("YeniBaslik"));
    let (status, reply) = crate::web::local_request_raw(
        &desk.data,
        "POST",
        "/api/private/names",
        Some(&json!({
            "session": session,
            "folder": desk.real,
            "answers": [{"name": "Caner Demir", "answer": "person"}],
            "pending_version": version,
        })),
    )
    .unwrap();
    assert_eq!(status, 200, "{reply}");
}
