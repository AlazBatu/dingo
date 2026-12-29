//! All names are invented. `claude` is a script that writes down what it hears, and each test looks
//! for the names in that and in the whole data folder.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;
use crate::adapter::AgentEvent;
use crate::engine::RunStatus;
use crate::private_run::tests::{Desk, PEOPLE, REAL};
use crate::private_view::View;
use crate::private_workspace::KeySource;
use crate::server::{ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, TakeBack};
use crate::store::decisions::DecisionReply;
use crate::store::StoredEvent;
use crate::transport::LocalStream;

const AYSE: &str = PEOPLE[0];
const KAAN: &str = PEOPLE[1];

impl Desk {
    fn data(&self) -> PathBuf {
        self.path("home/data")
    }

    fn all(&self) -> PrivateWorkspaces {
        PrivateWorkspaces::new(&self.data())
    }

    /// The pseudonym that the copy has for a person.
    pub fn code(&self, name: &str) -> String {
        let person = UserText::from(name).accept(&self.data(), &self.work());
        let code = person.unwrap().into_text();
        assert!(code.starts_with("Kişi_"), "{code}");
        code
    }

    /// Lets `claude` do `shell` for each message, and then say `answer`.
    fn agent(&self, at: &str, shell: &str, answer: &[&str]) {
        let say = |text: &&str| {
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":text}}})
                .to_string()
        };
        let said: Vec<_> = answer.iter().map(say).collect();
        self.write("answer", &(said.join("\n") + "\n"));
        let (log, answer) = (self.path("claude.log"), self.path("answer"));
        self.script(
            at,
            &format!(
                "echo started >> '{log}'\nhear() {{ IFS= read -r line && printf 'heard %s\\n' \"$line\" >> '{log}'; }}\n\
                 while hear; do case \"$line\" in *'\"type\":\"user\"'*)\n{shell}\ncat '{answer}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"ok\"}}'\nexit ;;\nesac; done\n",
                log = log.display(),
                answer = answer.display(),
            ),
        );
    }

    /// Fails when a name stands anywhere in the data folder but in `private-vault/`.
    fn check_no_name(&self, when: &str) {
        fn look(folder: &Path, names: &[&str], when: &str) {
            for entry in fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() && !path.ends_with("private-vault") {
                    look(&path, names, when);
                } else if kind.is_file() {
                    let bytes = fs::read(&path).unwrap();
                    let has = |name: &&&str| {
                        let name = name.as_bytes();
                        bytes.windows(name.len()).any(|part| part == name)
                    };
                    let found = names.iter().find(has);
                    assert_eq!(found, None, "{when}: {}", path.display());
                }
            }
        }
        look(&self.data(), &names(), when);
        let log = fs::read_to_string(self.path("claude.log")).unwrap_or_default();
        let found = names().into_iter().find(|name| log.contains(name));
        assert_eq!(found, None, "{when}: the agent heard it");
    }

    fn events(&self, run: &RunRecord) -> Vec<StoredEvent> {
        self.store.list_events(&run.id).unwrap()
    }
}

/// What gives a person away, also in part.
fn names() -> Vec<&'static str> {
    let parts = PEOPLE.iter().flat_map(|name| name.split(' '));
    parts.chain(["Dingo sonuçları"]).collect()
}

/// What the user sees of the chat.
fn on_screen(desk: &Desk, run: &RunRecord) -> String {
    let view = View::of(&desk.data(), &desk.work());
    assert_eq!(view.names_are_hidden(), None);
    let shown = view.events(desk.events(run), false, |_| true);
    let shown: Vec<_> = shown.into_iter().map(|event| event.on_screen()).collect();
    serde_json::to_string(&shown).unwrap()
}

/// A turn that ends with an error keeps its text as well.
#[test]
fn the_engine_masks_the_first_message_and_the_next_ones() {
    let desk = Desk::new();
    desk.agent("claude", ":", &["tamam"]);
    let mut options = desk.options(&desk.work(), "alpha");
    options.prompt = format!("{AYSE} için mektup yaz").into();
    let run = desk.run(&options).unwrap();
    let ayse = desk.code(AYSE);
    assert_eq!(run.prompt, format!("{ayse} için mektup yaz"));
    let next = desk.go_on_asking(&run, &format!("Şimdi {KAAN} için"), None);
    assert_eq!(next.unwrap().status, RunStatus::Completed);

    let (heard, kaan) = (
        fs::read_to_string(desk.path("claude.log")).unwrap(),
        desk.code(KAAN),
    );
    assert!(
        heard.contains(&format!("{ayse} için mektup yaz")),
        "{heard}"
    );
    assert!(heard.contains(&format!("Şimdi {kaan} için")), "{heard}");
    desk.check_no_name("after two turns");
    let shown = on_screen(&desk, &run);
    assert!(shown.contains(&format!("Şimdi {KAAN} için")), "{shown}");

    // The summary for a fresh start is made of what the chat has.
    desk.agent("claude", ":", &["özet"]);
    crate::engine::compact_run(&desk.store, &run.id).unwrap();
    desk.go_on_asking(&run, &format!("{AYSE} yine"), None)
        .unwrap();
    desk.check_no_name("after a summary");
}

#[test]
fn what_cannot_be_masked_is_neither_stored_nor_sent() {
    type Breaks = fn(&Desk);
    let breaks: [(&str, Breaks); 3] = [
        ("no key", |desk| {
            fs::remove_file(desk.path("key/key")).unwrap()
        }),
        ("another key", |desk| {
            fs::write(desk.path("key/key"), "1e".repeat(32)).unwrap();
        }),
        ("no vault", |desk| {
            let folders = desk.path("home/data/private-vault/folders");
            let folder = fs::read_dir(folders).unwrap().next().unwrap().unwrap();
            fs::remove_file(folder.path().join("vault")).unwrap();
        }),
    ];
    for (how, break_it) in breaks {
        let desk = Desk::new();
        let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
        let events = desk.events(&run).len();
        desk.log();
        break_it(&desk);

        let text = UserText::from(format!("{AYSE} için"));
        let mut options = desk.options(&desk.work(), "alpha");
        options.prompt = text.clone();
        let first = desk.run(&options).unwrap_err().to_string();
        let next = desk.go_on_asking(&run, text.typed(), None);
        let next = next.unwrap_err().to_string();
        let steer =
            crate::inbox::enqueue_from_user(&desk.data(), &run.id, "steer-1", &text, true, 1);
        let steer = steer.unwrap_err().to_string();
        let name = desk
            .store
            .rename_run(&run.id, AYSE)
            .unwrap_err()
            .to_string();
        for why in [first, next, steer, name] {
            assert!(why.contains(NOT_SENT), "{how}: {why}");
            assert!(
                !names().iter().any(|name| why.contains(name)),
                "{how}: {why}"
            );
            assert!(!why.contains('/'), "{how}: {why}");
        }
        assert_eq!(text.typed(), format!("{AYSE} için"));
        assert!(!format!("{text:?} {options:?}").contains("Ayşe"));
        assert_eq!(desk.store.list_runs(9).unwrap().len(), 1, "{how}");
        assert_eq!(desk.events(&run).len(), events, "{how}");
        assert_eq!(desk.log(), "", "{how}");
        desk.check_no_name(how);
    }
}

#[test]
fn the_user_hears_how_many_places_are_not_sure() {
    let desk = Desk::new();
    let accept = |text: &str, folder: &Path| UserText::from(text).accept(&desk.data(), folder);
    let sure = accept(&format!("{AYSE} aradı"), &desk.work()).unwrap();
    assert_eq!(sure.left(), Some(0));
    let part = accept("Ayşe aradı, Kaan gelmedi", &desk.work()).unwrap();
    assert!(part.left().unwrap() > 0, "{}", part.text());
    // It goes through again without the vault, which would ask for the key.
    fs::remove_file(desk.path("key/key")).unwrap();
    let again = UserText::from(sure.clone()).accept(&desk.data(), &desk.work());
    assert!(again.unwrap() == sure);

    // An ordinary session opens none either, and nothing is changed there.
    let open = accept(&format!("{AYSE} aradı"), &desk.path("project")).unwrap();
    assert_eq!(
        (open.left(), open.text()),
        (None, &*format!("{AYSE} aradı"))
    );
}

#[test]
fn what_the_user_copies_from_the_screen_is_masked_again() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let answer = format!("{code}'nin dosyası ({code}) hazır.");
    let shown = View::of(&desk.data(), &desk.work())
        .text(&answer)
        .on_screen();
    assert_eq!(shown, format!("{AYSE}'nin dosyası ({AYSE}) hazır."));
    let pasted = UserText::from(shown).accept(&desk.data(), &desk.work());
    assert_eq!(pasted.unwrap().text(), answer);
}

#[test]
fn the_name_of_a_session_and_an_answer_are_masked() {
    let desk = Desk::new();
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    let code = desk.code(AYSE);
    let named = desk.store.rename_run(&run.id, &format!("{AYSE} dosyası"));
    assert_eq!(named.unwrap().name.unwrap(), format!("{code} dosyası"));

    let question = json!({"title":format!("{code} mi?"),"options":[{"id":"a","label":"Evet"},{"id":"b","label":"Hayır"}],
        "recommended":"a","reversible":false,"diagram":{"parts":[{"id":"p","label":"x"},{"id":"q","label":"y"}]}});
    let features = Default::default();
    let asked = desk
        .store
        .decision_tool(&run.id, "ask_user", question, &features, 1);
    asked.unwrap();
    let id = desk.store.run_decisions(&run.id).unwrap()[0]["id"]
        .as_i64()
        .unwrap();
    let reply = DecisionReply::Answer {
        options: vec!["b".to_owned()],
        note: format!("Hayır, {KAAN}"),
        parts: BTreeMap::from([("p".to_owned(), format!("{AYSE} burada"))]),
    };
    assert_eq!(desk.store.reply_decision(id, &reply, 2).unwrap(), Some(0));
    let sent = desk.store.unsent_decisions().unwrap().remove(0).body;
    assert!(
        sent.contains(&desk.code(KAAN)) && sent.contains(&code),
        "{sent}"
    );
    desk.check_no_name("after the answer");
    let shown = View::of(&desk.data(), &desk.work());
    let shown = shown
        .all(desk.store.run_decisions(&run.id).unwrap())
        .on_screen();
    let shown = serde_json::to_string(&shown).unwrap();
    assert!(
        shown.contains(&format!("{AYSE} mi?")) && shown.contains(KAAN),
        "{shown}"
    );
}

/// Other sessions would read these, so nothing of them is kept.
#[test]
fn notes_routines_rooms_and_reviews_are_refused() {
    let desk = Desk::new();
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    let kind = crate::store::MemoryKind::Decision;
    let note = |folder: &Path| {
        let saved = (desk.store).add_memory(folder, None, kind, AYSE, KAAN, &[], &[], false);
        saved.map(drop).map_err(|err| err.to_string())
    };
    let review = crate::diff_review::DiffReviewState::new(&run.id);
    let review = crate::diff_review::save_diff_review(&desk.data(), &review);
    let room = desk
        .store
        .new_room(AYSE, Some(desk.work()), vec!["alpha".to_owned()]);
    let routine: crate::store::routines::Action = serde_json::from_value(json!({
        "action":"save","id":null,"project":desk.work(),
        "spec":{"name":AYSE,"bot":"alpha","prompt":KAAN,"cron":"0 9 * * *"}
    }))
    .unwrap();
    for refused in [
        note(&desk.work()),
        review.map_err(|err| err.to_string()),
        room.map(drop),
        desk.store
            .routine_action(routine)
            .map_err(|err| err.to_string()),
        desk.store
            .editor_board(&run.id, Some(json!({"body":AYSE})), None)
            .map(drop)
            .map_err(|err| err.to_string()),
    ] {
        let why = refused.unwrap_err();
        assert!(why.contains("private session"), "{why}");
    }
    desk.check_no_name("after the refusals");
    note(&desk.path("project")).unwrap();
}

/// The copy can have the file from the real folder, or the agent has written it.
#[test]
fn scheduled_jobs_of_a_copy_do_not_start() {
    let desk = Desk::new();
    let mut found = Vec::new();
    for folder in [desk.path("project"), desk.work()] {
        desk.run(&desk.options(&folder, "alpha")).unwrap();
        fs::create_dir_all(folder.join(".dingo")).unwrap();
        fs::write(folder.join(".dingo/schedules.toml"), "").unwrap();
        found = crate::server::discover_scheduled_projects(&desk.data());
    }
    assert_eq!(found, [desk.path("project")]);
}

#[test]
fn each_turn_brings_its_results() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let make = format!("printf '{code} geldi\\n' > '{code} mektup.md'; printf x > resim.bin");
    desk.agent("claude", &make, &["tamam"]);
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.error);
    let turns = || {
        let view = View::of(&desk.data(), &desk.work());
        let turns = view.turns(&run).unwrap().into_iter();
        turns.map(|turn| turn.on_screen()).collect::<Vec<_>>()
    };
    let Brought::Back(results) = &turns()[0].brought else {
        panic!("{:?}", turns());
    };
    assert_eq!(results.written, [format!("{AYSE} mektup.md")]);
    assert_eq!(results.not_returned.len(), 1, "{:?}", results.not_returned);
    let folder = results.folder.clone().unwrap();
    assert!(folder.starts_with(desk.path(REAL)));
    let letter = fs::read_to_string(folder.join(&results.written[0])).unwrap();
    assert_eq!(letter, format!("{AYSE} geldi\n"));
    assert!(!format!("{:?}", turns()).contains("Ayşe"));

    // The user changes an original, and the vault cannot be opened for a while.
    desk.write(&format!("{REAL}/notlar.md"), "yeni\n");
    desk.agent(
        "claude",
        &format!(
            "printf '{code}\\n' > iki.md; rm '{}'",
            desk.path("key/key").display()
        ),
        &["tamam"],
    );
    let next = desk.go_on(&run).unwrap();
    assert_eq!(next.status, RunStatus::Completed, "{:?}", next.error);
    assert_eq!(desk.all().turns("s1").unwrap().len(), 2);
    let missing =
        |turn: &crate::private_workspace::Turn| matches!(turn.brought, Brought::Missing { .. });
    assert!(missing(&desk.all().turns("s1").unwrap()[1]));
    let events = serde_json::to_string(
        &desk
            .events(&run)
            .iter()
            .map(|e| &e.event)
            .collect::<Vec<_>>(),
    );
    assert!(events.unwrap().contains("not in your folder yet"));
    bring_results_again(&desk.store, &desk.data(), &run.id).unwrap_err();

    desk.write("key/key", &"0f".repeat(32));
    fs::set_permissions(desk.path("key/key"), fs::Permissions::from_mode(0o600)).unwrap();
    let said = bring_results_again(&desk.store, &desk.data(), &run.id).unwrap();
    assert!(said.contains("1 file"), "{said}");
    assert_eq!(turns().len(), 2);
    let Brought::Back(results) = &turns()[1].brought else {
        panic!("{:?}", turns());
    };
    assert_eq!(results.written, ["iki.md"]);
    assert_eq!(results.changed_originals, ["notlar.md"]);
    // Once more changes nothing.
    bring_results_again(&desk.store, &desk.data(), &run.id).unwrap();
    assert_eq!(turns()[1].brought, Brought::Back(results.clone()));

    desk.agent("claude", ":", &["tamam"]);
    desk.go_on(&run).unwrap();
    desk.check_no_name("after the results");
}

/// Dingo was cut off after the agent had worked, or could not keep what came of it.
#[test]
fn a_turn_without_a_record_brings_its_results_and_not_those_of_an_older_one() {
    let desk = Desk::new();
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    assert_eq!(desk.all().turns("s1").unwrap().len(), 1);
    let seq = desk.store.next_event_seq(&run.id).unwrap();
    let (role, text) = ("alpha", "geç kalan".to_owned());
    let event = AgentEvent::TextDelta { text };
    desk.store.append_event(&run.id, seq, role, &event).unwrap();
    fs::write(desk.work().join("gec.md"), "x\n").unwrap();
    for _ in 0..2 {
        bring_results_again(&desk.store, &desk.data(), &run.id).unwrap();
        let turns = desk.all().turns("s1").unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].seq, seq);
        assert!(matches!(&turns[1].brought, Brought::Back(back) if back.written == ["gec.md"]));
    }
}

#[test]
fn text_for_a_session_that_nobody_knows_is_not_stored() {
    let desk = Desk::new();
    let send = |data: &Path| {
        crate::inbox::enqueue_from_user(data, "yok-1", "steer-1", &AYSE.into(), true, 1)
    };
    for data in [desk.data(), desk.path("project")] {
        let refused = send(&data).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::NotFound);
        assert!(!data.join("inbox/yok-1.json").exists());
    }
    desk.check_no_name("after the refusal");
}

#[test]
fn a_stopped_turn_brings_what_is_there() {
    let desk = Desk::new();
    let ready = desk.path("ready");
    let shell = format!(
        "printf 'yarım\\n' > yarim.md; touch '{}'; sleep 20",
        ready.display()
    );
    desk.agent("claude", &shell, &["tamam"]);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut options = desk.options(&desk.work(), "alpha");
    options.cancel_flag = Some(stop.clone());
    let waiter = std::thread::spawn(move || {
        let began = Instant::now();
        while !ready.exists() && began.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let run = desk.run(&options).unwrap();
    waiter.join().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
    let turns = desk.all().turns("s1").unwrap();
    assert!(matches!(&turns[0].brought, Brought::Back(back) if back.written == ["yarim.md"]));
}

#[test]
fn the_copy_goes_with_its_last_chat_and_the_results_stay() {
    let desk = Desk::new();
    desk.agent("claude", "echo a > a.md", &["tamam"]);
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    let ordinary = desk
        .run(&desk.options(&desk.path("project"), "alpha"))
        .unwrap();
    let delete = |run: &RunRecord| {
        let stays = delete_copy_of(&desk.store, &desk.data(), run)?;
        desk.store.delete_run(&run.id).unwrap();
        Ok::<_, String>(stays)
    };
    let fork = desk.store.fork_run(&run.id, None).unwrap();
    assert_eq!(delete(&ordinary), Ok(None));
    assert_eq!(delete(&fork), Ok(None));
    assert!(desk.work().join("a.md").exists());

    // Something else in the place of the folder with the copies.
    let (copies, aside) = (desk.path("home/data/private"), desk.path("aside"));
    fs::rename(&copies, &aside).unwrap();
    fs::write(&copies, "").unwrap();
    let why = delete(&run).unwrap_err();
    assert!(why.starts_with("The session was not deleted."), "{why}");
    assert!(desk.store.get_run(&run.id).unwrap().is_some());
    fs::remove_file(&copies).unwrap();
    fs::rename(&aside, &copies).unwrap();

    assert_eq!(delete(&run), Ok(Some(STAYS)));
    assert!(!desk.path("home/data/private/s1").exists());
    assert!(desk.store.get_run(&run.id).unwrap().is_none());
    assert!(desk.all().turns("s1").unwrap().is_empty());
    let results = fs::read_dir(desk.path(REAL).join("Dingo sonuçları")).unwrap();
    assert_eq!(results.count(), 1);
    assert!(desk
        .path("home/data/private-vault/folders")
        .read_dir()
        .unwrap()
        .next()
        .is_some());
}

/// The project of an ordinary session can be anywhere, also behind a disk that is gone.
#[test]
fn an_ordinary_session_whose_folder_is_broken_can_be_deleted() {
    let desk = Desk::new();
    let link = |name: &str, to: PathBuf| {
        std::os::unix::fs::symlink(to, desk.path(name)).unwrap();
        desk.path(name)
    };
    desk.write("file", "");
    let copy = desk.work();
    fs::create_dir(desk.path("later")).unwrap();
    let mut run = desk
        .run(&desk.options(&desk.path("project"), "alpha"))
        .unwrap();
    for broken in [
        link("broken", desk.path("gone")),
        link("to-broken", "broken".into()),
        link("circle", desk.path("circle")),
        link("sub", desk.path("gone")).join("project"),
        desk.path("file/project"),
        desk.path("nothing"),
    ] {
        run.project_root = broken;
        let deleted = delete_copy_of(&desk.store, &desk.data(), &run);
        assert_eq!(deleted, Ok(None), "{}", run.project_root.display());
    }
    // This one leads to a copy, and nobody knows to which.
    let lost = link("home/data/private/lost", desk.path("gone"));
    for unclear in [link("to-lost", lost.join("work")), lost] {
        run.project_root = unclear;
        let why = delete_copy_of(&desk.store, &desk.data(), &run).unwrap_err();
        assert!(why.starts_with("The session was not deleted."), "{why}");
    }
    assert!(copy.join("notlar.md").exists());
}

/// The page or `dingo results` is another process than the one that starts the next turn.
#[test]
fn results_are_not_read_while_a_turn_has_the_copy() {
    let desk = Desk::new();
    desk.agent("claude", "echo a > a.md", &["tamam"]);
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    let again = || bring_results_again(&desk.store, &desk.data(), &run.id);
    again().unwrap();
    let data = desk.data();
    let start = crate::private_run::Start {
        run_id: &run.id,
        data_dir: &data,
        project_root: &desk.work(),
        provider: crate::adapter::ProviderId::CLAUDE,
        parent: None,
        trigger: None,
    };
    // Its status does not say yet that it works.
    let turn = crate::private_run::Place::enter(&start).unwrap();
    let fork = crate::private_run::Place::enter(&start).unwrap();
    assert_eq!(again(), Err(Error::Working.to_string()));
    drop(turn);
    assert_eq!(again(), Err(Error::Working.to_string()));
    drop(fork);
    again().unwrap();

    // The next turn waits until they are read.
    let reads = desk.all().stop_turns("s1").unwrap();
    std::thread::scope(|threads| {
        let turn = threads.spawn(|| crate::private_run::Place::enter(&start).map(drop));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!turn.is_finished());
        drop(reads);
        turn.join().unwrap().unwrap();
    });
}

/// A client of the daemon, as the page and the terminal are.
struct Client {
    stream: LocalStream,
    lines: BufReader<LocalStream>,
}

impl Client {
    /// Gives every answer to `request`, and an error as one.
    fn ask(&mut self, request: ClientRequest) -> Result<Vec<ServerMessage>, String> {
        for (id, request) in [("ask", request), ("end", ClientRequest::Ping)] {
            let envelope = ClientEnvelope {
                req_id: Some(id.to_owned()),
                protocol_version: None,
                request,
            };
            writeln!(self.stream, "{}", serde_json::to_string(&envelope).unwrap()).unwrap();
        }
        let (mut answers, mut refused) = (Vec::new(), None);
        loop {
            let mut line = String::new();
            assert!(
                self.lines.read_line(&mut line).unwrap() > 0,
                "the daemon is gone"
            );
            let answer: ServerEnvelope = serde_json::from_str(&line).unwrap();
            for name in names() {
                assert!(!line.contains(name), "the daemon said {line}");
            }
            match (answer.req_id.as_deref(), answer.message) {
                (Some("end"), _) => return refused.map_or(Ok(answers), Err),
                (Some("ask"), ServerMessage::Error { message }) => refused = Some(message),
                (_, message) => answers.push(message),
            }
        }
    }
}

fn left(answers: &[ServerMessage]) -> Option<u64> {
    let told = |answer: &ServerMessage| match answer {
        ServerMessage::TextAccepted { left } => Some(*left),
        _ => None,
    };
    answers.iter().find_map(told)
}

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let began = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(began.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every way in, through the daemon and with the agent at work.
#[test]
fn the_daemon_masks_every_way_in() {
    let name = "private_chat::tests::the_daemon_masks_every_way_in";
    let Some(home) = crate::test_home::enter(name) else {
        return;
    };
    let desk = Desk::new();
    let stand_in = desk.path("stand-in").to_str().unwrap().to_owned();
    let stand_in = Box::leak(stand_in.into_boxed_str());
    crate::sandbox::STAND_IN_EVERYWHERE.set(stand_in).unwrap();
    // A socket has a short path.
    let data = PathBuf::from("/tmp").join(format!("dg-{}", &uuid::Uuid::new_v4().to_string()[..8]));
    std::os::unix::fs::symlink(desk.data(), &data).unwrap();
    let _ = PrivateWorkspaces::with_keys(&data, KeySource::File(desk.path("key/key")));
    let (code, kaan) = (desk.code(AYSE), desk.code(KAAN));
    let claude = home.join("bin/claude");
    let agent = |shell: &str| {
        desk.agent("claude", shell, &["bitti"]);
        fs::copy(desk.path("claude"), &claude).unwrap();
    };
    agent(":");

    let daemon = data.clone();
    std::thread::spawn(move || crate::server::run_server(&daemon));
    let socket = crate::server::socket_path(&data);
    let stream = wait_for("the daemon", || LocalStream::connect(&socket).ok());
    let lines = BufReader::new(stream.try_clone().unwrap());
    let mut client = Client { stream, lines };
    let start = |folder: PathBuf, prompt: String| {
        let request = json!({"cmd":"start","project_root":folder,"prompt":prompt,"provider":"claude",
            "no_review":true,"auto_merge":false,"trigger":"user"});
        serde_json::from_value::<ClientRequest>(request).unwrap()
    };
    let now = |id: &str| desk.store.get_run(id).unwrap().unwrap();
    let done = |id: &str| {
        // The run is free again when its turn has reached its end and the results are there.
        wait_for("the turn", || {
            let run = now(id);
            assert_ne!(run.status, RunStatus::Failed, "{:?}", run.error);
            (run.status == RunStatus::Completed).then_some(())
        });
        std::thread::sleep(Duration::from_millis(300));
    };

    let started = client
        .ask(start(desk.work(), format!("{AYSE} için")))
        .unwrap();
    assert_eq!(left(&started), Some(0), "{started:?}");
    let id = started.iter().find_map(|answer| match answer {
        ServerMessage::Started { run_id } => Some(run_id.clone()),
        _ => None,
    });
    let id = id.unwrap();
    done(&id);
    assert_eq!(now(&id).prompt, format!("{code} için"));
    desk.log();

    let follow = client.ask(ClientRequest::FollowOnce {
        run_id: id.clone(),
        message_id: "m1".to_owned(),
        prompt: format!("Sırada {KAAN}").into(),
        no_review: true,
        written_ms: None,
    });
    assert_eq!(left(&follow.unwrap()), Some(0));
    done(&id);

    // Instead of that message another one.
    let last = |id: &str| {
        let events = desk.store.list_events(id).unwrap();
        let of_user = events
            .iter()
            .rfind(|event| event.role == "user")
            .unwrap()
            .seq;
        (of_user, events.last().unwrap().seq)
    };
    let (before_seq, seen_seq) = last(&id);
    let edited = client.ask(ClientRequest::TakeBack(TakeBack {
        run_id: id.clone(),
        before_seq,
        seen_seq: before_seq - 1,
        own: vec![format!("Sırada {KAAN}").into()],
        restore_files: false,
        prompt: Some(format!("Önce {AYSE}").into()),
        no_review: true,
    }));
    assert_eq!(left(&edited.unwrap()), Some(0));
    wait_for("the new message", || (last(&id).0 > seen_seq).then_some(()));
    done(&id);

    // A question of the agent, and a message while it works.
    let question = json!({"type":"control_request","request_id":"q","request":{"subtype":"can_use_tool",
        "tool_name":"AskUserQuestion","input":{"questions":[{"question":format!("{code} mi?"),
        "options":[{"label":"Evet"},{"label":"Hayır"}]}]}}});
    desk.write("question", &format!("{question}\n"));
    agent(&format!(
        "cat '{}'\nhear\nhear",
        desk.path("question").display()
    ));
    let follow = ClientRequest::Follow {
        run_id: id.clone(),
        prompt: "Devam".into(),
        no_review: true,
    };
    assert_eq!(left(&client.ask(follow).unwrap()), Some(0));
    let asked = wait_for("the question", || {
        let open = desk.store.waiting_decisions().unwrap();
        open.first().and_then(|row: &Value| row["id"].as_i64())
    });
    let steered = crate::inbox::enqueue_from_user(
        &data,
        &id[..8],
        "steer-1",
        &format!("Unutma: {KAAN}").into(),
        false,
        1,
    );
    assert_eq!(steered.unwrap().1, Some(0));
    let reply = DecisionReply::Answer {
        options: Vec::new(),
        note: format!("Hayır, {KAAN}"),
        parts: BTreeMap::new(),
    };
    let answered = client.ask(ClientRequest::ReplyDecision { id: asked, reply });
    assert_eq!(left(&answered.unwrap()), Some(0));
    done(&id);
    client
        .ask(ClientRequest::Rename {
            run_id: id.clone(),
            name: format!("{AYSE} işi"),
        })
        .unwrap();

    let heard = desk.log();
    for said in [
        format!("Sırada {kaan}"),
        format!("Önce {code}"),
        format!("Unutma: {kaan}"),
        format!("Hayır, {kaan}"),
    ] {
        assert!(heard.contains(&said), "no {said} in {heard}");
    }
    assert!(!names().iter().any(|name| heard.contains(name)), "{heard}");
    assert_eq!(now(&id).name.unwrap(), format!("{code} işi"));
    desk.check_no_name("after every way in");

    // The daemon never opens a vault to show a name.
    let view = View::of(&desk.data(), &desk.work());
    assert!(view.names_are_hidden().is_some());
    assert_eq!(view.text(&code).on_screen(), code);

    // The parts of a meeting would reach the agent as they are, so they do not start a session.
    let runs = desk.store.list_runs(9).unwrap().len();
    let draft = uuid::Uuid::new_v4().to_string();
    let part = format!("home/data/attachments/{draft}/1.md");
    desk.write(&part, &format!("{AYSE}: Merhaba"));
    let folders = || {
        fs::read_dir(desk.data().join("attachments"))
            .unwrap()
            .count()
    };
    let before = folders();
    let prompt = format!("{} oku", desk.path(&part).display());
    let mut with_parts = start(desk.work(), prompt);
    let ClientRequest::Start { meeting_draft, .. } = &mut with_parts else {
        unreachable!()
    };
    *meeting_draft = Some(draft);
    assert_eq!(client.ask(with_parts).unwrap_err(), ATTACHMENTS_REFUSED);
    assert_eq!(folders(), before, "the parts were handed over");
    assert_eq!(desk.store.list_runs(9).unwrap().len(), runs);
    assert_eq!(desk.log(), "");

    // Without the key nothing starts, and an ordinary session does not need it.
    fs::remove_file(desk.path("key/key")).unwrap();
    let follow = ClientRequest::Follow {
        run_id: id.clone(),
        prompt: AYSE.into(),
        no_review: true,
    };
    for request in [start(desk.work(), AYSE.to_owned()), follow] {
        let why = client.ask(request).unwrap_err();
        assert!(why.starts_with(NOT_SENT), "{why}");
    }
    assert_eq!(desk.store.list_runs(9).unwrap().len(), runs);
    assert_eq!(desk.log(), "");
    let open = client.ask(start(desk.path("project"), "Merhaba".to_owned()));
    assert_eq!(left(&open.unwrap()), None);

    // The copy goes with the session.
    let delete = ClientRequest::DeleteRun {
        run_id: id.clone(),
        force: false,
    };
    let deleted = client.ask(delete).unwrap();
    let told = |answer: &ServerMessage| matches!(answer, ServerMessage::Deleted { stays: Some(text), .. } if text == STAYS);
    assert!(deleted.iter().any(told), "{deleted:?}");
    assert!(!desk.work().exists());
    let _ = fs::remove_file(data);
}

#[test]
fn the_types_show_no_text() {
    let text = UserText::from(AYSE);
    let request = ClientRequest::Follow {
        run_id: "r".to_owned(),
        prompt: text.clone(),
        no_review: true,
    };
    assert!(!format!("{request:?}").contains("Ayşe"));
    let sent = serde_json::to_value(&request).unwrap();
    assert_eq!(sent["prompt"], AYSE);
    let shown = View::of(Path::new("/"), Path::new("/")).all(AgentEvent::TextDelta {
        text: AYSE.to_owned(),
    });
    assert!(!format!("{shown:?}").contains("Ayşe"));
}
