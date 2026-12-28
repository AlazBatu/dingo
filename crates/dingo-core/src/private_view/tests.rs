//! All names are invented.

use serde_json::json;

use super::*;
use crate::private_run::tests::{Desk, PEOPLE};

const AYSE: &str = PEOPLE[0];
const KAAN: &str = PEOPLE[1];

fn view(desk: &Desk) -> View {
    let view = View::of(&desk.path("home/data"), &desk.work());
    assert_eq!(view.names_are_hidden(), None);
    view
}

fn event(seq: i64, role: &str, event: AgentEvent) -> StoredEvent {
    let made =
        json!({"id":seq,"run_id":"r","seq":seq,"role":role,"event":event,"created_at_ms":seq});
    serde_json::from_value(made).unwrap()
}

fn say(text: &str) -> AgentEvent {
    let text = text.to_owned();
    AgentEvent::TextDelta { text }
}

/// All that the agent says in these events.
fn said(events: impl IntoIterator<Item = AgentEvent>) -> String {
    let text = |event| match event {
        AgentEvent::TextDelta { text } => text,
        _ => String::new(),
    };
    events.into_iter().map(text).collect()
}

#[test]
fn an_answer_cut_anywhere_has_the_real_names() {
    let desk = Desk::new();
    let view = view(&desk);
    let answer = format!("Önce {}'e sor, sonra {}", desk.code(AYSE), desk.code(KAAN));
    let whole = format!("Önce {AYSE}'e sor, sonra {KAAN}");
    let usage = AgentEvent::Usage {
        input_tokens: 1,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cumulative: false,
    };
    let cuts = answer.char_indices().map(|(at, _)| at).skip(1);
    for cut in cuts {
        let (first, second) = answer.split_at(cut);
        // The user writes and Claude counts in between.
        let events = [
            event(0, "alpha", say(first)),
            event(1, "user", say("dur")),
            event(2, "alpha", usage.clone()),
            event(3, "alpha", say(second)),
            event(4, "alpha", AgentEvent::Completed { summary: None }),
        ];
        let of_agent = |event: &StoredEvent| event.role == "alpha";
        let stored = view.events(events.to_vec(), false, of_agent).into_iter();
        assert_eq!(
            said(stored.map(|shown| shown.on_screen().event)),
            whole,
            "{cut}"
        );

        let mut live = view.live();
        let mut shown = Vec::new();
        for one in events {
            shown.extend(live.next(&one.role, one.event));
        }
        shown.extend(live.finish());
        let shown = shown.into_iter().filter(|(role, _)| role == "alpha");
        assert_eq!(
            said(shown.map(|(_, event)| event.on_screen())),
            whole,
            "{cut}"
        );

        // A page that asks again and again, after what it has seen.
        let (mut after, mut seen) = (-1, String::new());
        let parts = [
            event(0, "alpha", say(first)),
            event(1, "alpha", say(second)),
        ];
        for (known, is_working) in [(1, true), (2, true), (2, false)] {
            let known = parts[..known].to_vec();
            for shown in view.events(known, is_working, |event| event.seq > after) {
                let shown = shown.on_screen();
                after = shown.seq;
                seen += &said([shown.event]);
            }
        }
        assert_eq!(seen, whole, "{cut}");
    }
}

#[test]
fn arguments_questions_and_requests_have_the_real_names_and_the_same_ids() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let call = AgentEvent::ToolCall {
        name: "Write".to_owned(),
        input: json!({"file_path":format!("{code}.md"),"n":3,"answers":{format!("{code} mi?"):"Evet"}}),
    };
    let AgentEvent::ToolCall { input, .. } = view(&desk).all(call).on_screen() else {
        panic!("another event");
    };
    let real =
        json!({"file_path":format!("{AYSE}.md"),"n":3,"answers":{format!("{AYSE} mi?"):"Evet"}});
    assert_eq!(input, real);

    let request = crate::permissions::ApprovalRequest {
        request_id: code.clone(),
        run_id: "r".to_owned(),
        tool_name: "bash".to_owned(),
        summary: format!("bash: cat {code}.md"),
        input_preview: format!("{{\"command\":\"cat {code}.md\"}}"),
        input_json: String::new(),
    };
    let shown = view(&desk).all(request).on_screen();
    assert_eq!(shown.request_id, code);
    assert_eq!(shown.summary, format!("bash: cat {AYSE}.md"));
    assert_eq!(
        shown.input_preview,
        format!("{{\"command\":\"cat {AYSE}.md\"}}")
    );

    let unknown = "Kişi_987 ve Firma_987";
    assert_eq!(view(&desk).text(unknown).on_screen(), unknown);
}

#[test]
fn nobody_who_works_for_an_agent_can_look() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let (data, work) = (desk.path("home/data"), desk.work());
    let look = || {
        let view = View::of(&data, &work);
        assert!(view.names_are_hidden().is_some());
        let run = desk.store.list_runs(1).unwrap().remove(0);
        assert!(view.turns(&run).is_err());
        assert_eq!(view.text(&code).on_screen(), code);
    };
    desk.run(&desk.options(&work, "alpha")).unwrap();
    {
        let start = crate::private_run::Start {
            run_id: "r",
            data_dir: &data,
            project_root: &work,
            provider: crate::adapter::ProviderId::CLAUDE,
            parent: None,
            trigger: None,
        };
        let _place = crate::private_run::Place::enter(&start).unwrap();
        look();
    }
    {
        let _run = crate::tools::enter_run_context(crate::tools::ToolRunContext {
            run_id: "other".to_owned(),
            data_dir: data.clone(),
            project_root: desk.path("project"),
            read_only: true,
            max_tool_calls: 1,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
            actor: crate::actor::ActorContext::user(),
        });
        look();
    }
    assert_eq!(view(&desk).text(&code).on_screen(), AYSE);
    // Without the key the user sees the codes and why.
    std::fs::remove_file(desk.path("key/key")).unwrap();
    opened().clear();
    look();
}

#[test]
fn an_open_vault_serves_until_it_changes_and_an_ordinary_session_opens_none() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let _ = view(&desk);
    // The key is asked for once.
    std::fs::rename(desk.path("key/key"), desk.path("key/away")).unwrap();
    assert_eq!(view(&desk).text(&code).on_screen(), AYSE);
    assert!(!View::of(&desk.path("home/data"), &desk.path("project")).is_private());
    std::fs::rename(desk.path("key/away"), desk.path("key/key")).unwrap();

    // A new value in a message comes into the vault, and the screen knows it at once.
    let mail = crate::private_chat::UserText::from("yeni.kisi@uydurma.example");
    let mail = mail.accept(&desk.path("home/data"), &desk.work()).unwrap();
    assert!(!mail.text().contains("yeni.kisi"), "{}", mail.text());
    let shown = view(&desk).text(mail.text()).on_screen();
    assert_eq!(shown, "yeni.kisi@uydurma.example");
}

#[test]
fn the_user_finds_a_file_under_its_real_name() {
    let desk = Desk::new();
    let code = desk.code(AYSE);
    let file = desk.work().join("alt").join(format!("{code}.md"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "x").unwrap();
    let view = view(&desk);
    let shown = format!("alt/{AYSE}.md");
    assert_eq!(view.file_in_copy(Path::new(&shown)), Some(file.clone()));
    assert_eq!(view.file_in_copy(&desk.work().join(&shown)), Some(file));
    assert_eq!(view.file_in_copy(Path::new("alt/yok.md")), None);
}

/// The page sends these IDs back, and the store only knows them as the agent wrote them.
#[test]
fn a_decision_can_be_answered_with_what_the_screen_has() {
    let desk = Desk::new();
    let run = desk.run(&desk.options(&desk.work(), "alpha")).unwrap();
    let (ayse, kaan) = (desk.code(AYSE), desk.code(KAAN));
    let question = json!({
        "title":format!("{ayse} mi, {kaan} mı?"),
        "options":[
            {"id":ayse,"label":ayse,"parts":{&ayse:format!("{ayse} burada")}},
            {"id":kaan,"label":kaan}
        ],
        "recommended":ayse,"reversible":false,
        "diagram":{
            "parts":[{"id":ayse,"label":ayse},{"id":kaan,"label":kaan}],
            "links":[{"from":ayse,"to":kaan}]
        }
    });
    let asked = (desk.store).decision_tool(&run.id, "ask_user", question, &Default::default(), 1);
    asked.unwrap();
    let shown = || {
        let rows = desk.store.run_decisions(&run.id).unwrap();
        view(&desk).all(rows).on_screen().remove(0)
    };

    let card = shown();
    let body = &card["body"];
    assert_eq!(body["title"], format!("{AYSE} mi, {KAAN} mı?"));
    assert_eq!(body["options"][0]["label"], AYSE);
    assert_eq!(body["options"][0]["parts"][&ayse], format!("{AYSE} burada"));
    assert_eq!(body["recommended"], body["options"][0]["id"]);
    let diagram = &body["diagram"];
    assert_eq!(diagram["parts"][1]["label"], KAAN);
    assert_eq!(diagram["links"][0]["from"], diagram["parts"][0]["id"]);
    assert_eq!(diagram["links"][0]["to"], diagram["parts"][1]["id"]);

    let reply = json!({
        "action":"answer","options":[body["recommended"]],"note":format!("{KAAN} değil"),
        "parts":{diagram["links"][0]["to"].as_str().unwrap():"kalsın"}
    });
    let reply = serde_json::from_value(reply).unwrap();
    (desk.store)
        .reply_decision(card["id"].as_i64().unwrap(), &reply, 2)
        .unwrap();
    let answer = &shown()["answer"];
    assert_eq!(answer["options"][0], body["options"][0]["id"]);
    assert_eq!(answer["note"], format!("{KAAN} değil"));
    assert_eq!(answer["parts"][&kaan], "kalsın");
}

/// Tools have fields with the names that a decision has for its IDs.
#[test]
fn the_same_words_in_another_tool_are_texts() {
    let desk = Desk::new();
    let (ayse, kaan) = (desk.code(AYSE), desk.code(KAAN));
    let of = |from: &str, to: &str| json!({"from":from,"to":to,"links":[from],"options":[to],"recommended":from});
    let shown = view(&desk).all(of(&ayse, &kaan)).on_screen();
    assert_eq!(shown, of(AYSE, KAAN));
}

/// Whoever asks keeps what the user typed on the disk, or lets them edit a file.
#[test]
fn a_session_that_nobody_can_name_counts_as_private() {
    let desk = Desk::new();
    let data = desk.path("home/data");
    let link = |name: &str, to: &str| {
        let link = desk.path(name);
        std::os::unix::fs::symlink(desk.path(to), &link).unwrap();
        link
    };
    let hidden = |folder: &Path| {
        assert!(is_private(&data, folder), "{}", folder.display());
        let view = View::of(&data, folder);
        assert!(view.is_private(), "{}", folder.display());
        assert!(view.names_are_hidden().is_some(), "{}", folder.display());
        assert_eq!(view.file_in_copy(Path::new("a.md")), None);
    };
    // A link to the copy is the copy.
    let to_copy = link("to-copy", "home/data/private/s1/work");
    assert!(is_private(&data, &to_copy));
    assert_eq!(View::of(&data, &to_copy).names_are_hidden(), None);

    hidden(&data.join("private/s1/../s2/work"));
    hidden(&data.join("private/no name/work"));
    link("home/data/private/s1/lost", "home/data/private/s1/gone");
    hidden(&data.join("private/s1/lost"));
    hidden(&link("to-lost", "home/data/private/s1/lost"));

    // Nobody can follow these either, but no copy is near.
    desk.write("file", "");
    for ordinary in [link("broken", "gone"), desk.path("file/project")] {
        assert!(!is_private(&data, &ordinary), "{}", ordinary.display());
        assert!(!View::of(&data, &ordinary).is_private());
    }
}
