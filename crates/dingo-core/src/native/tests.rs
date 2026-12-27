use super::*;
use crate::store::SqliteStore;
use crate::tools::{enter_run_context, ToolRunContext};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;

/// Reads one request, its head and its body.
fn request(socket: &mut TcpStream) -> String {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, length)| length.trim().parse().unwrap());
            if body.len() >= length {
                return text;
            }
        }
        match socket.read(&mut chunk) {
            Ok(0) | Err(_) => return text,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
}

/// A server that gives these answers one after the other, and returns what it was asked. An
/// answer that begins with `data:` is a stream.
pub(crate) fn server(answers: Vec<(u16, String)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let asked = std::thread::spawn(move || {
        let answer = |(status, body): (u16, String)| {
            let mut socket = listener.accept().unwrap().0;
            let asked = request(&mut socket);
            let kind = if body.starts_with("data:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            let length = body.len();
            let _ = socket.write_all(format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}").as_bytes());
            asked
        };
        answers.into_iter().map(answer).collect()
    });
    (address, asked)
}

pub(crate) fn answer_once(body: &str) -> (String, JoinHandle<String>) {
    let (address, asked) = server(vec![(200, body.to_owned())]);
    (
        address,
        std::thread::spawn(move || asked.join().unwrap().remove(0)),
    )
}

fn stream(events: &[Value]) -> (u16, String) {
    let lines = events.iter().map(|event| format!("data: {event}\n\n"));
    (200, lines.collect::<String>() + "data: [DONE]\n\n")
}

fn body(request: &str) -> Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("dingo-native-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        Self(dir)
    }

    fn ask(&self, prompt: &str) -> AdapterRequest {
        AdapterRequest {
            prompt: prompt.to_owned(),
            working_dir: self.0.clone(),
            role_instructions: None,
        }
    }

    fn agent(&self, id: ProviderId, address: &str) -> NativeAgent {
        NativeAgent::new(id, Some("some-model"), &TimeoutsConfig::default())
            .with_sessions(self.0.join("sessions"))
            .with_route(Route {
                address: Some(address.to_owned()),
                key: Some("secret-key".to_owned()),
            })
    }

    fn run(&self) -> ToolRunContext {
        ToolRunContext {
            run_id: "run".to_owned(),
            data_dir: self.0.clone(),
            project_root: self.0.clone(),
            read_only: false,
            max_tool_calls: 10,
            cancel_flag: Some(Default::default()),
            permission_policy: Default::default(),
            approval_handler: None,
            actor: crate::actor::ActorContext::user(),
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn session(events: &[AgentEvent]) -> String {
    let id = events.iter().find_map(|event| match event {
        AgentEvent::Started { session_id, .. } => session_id.clone(),
        _ => None,
    });
    id.expect("a session")
}

fn texts(events: &[AgentEvent]) -> String {
    let text = |event: &AgentEvent| match event {
        AgentEvent::TextDelta { text } => Some(text.clone()),
        _ => None,
    };
    events.iter().filter_map(text).collect()
}

#[test]
fn a_streamed_answer_calls_a_tool_and_the_next_message_knows_it_all() {
    let folder = Folder::new();
    std::fs::write(folder.0.join("hello.txt"), "world\n").unwrap();
    let delta = |delta: Value| json!({"choices":[{"delta":delta}]});
    let call = |call: Value| delta(json!({ "tool_calls": [call] }));
    let (address, asked) = server(vec![
        stream(&[
            delta(
                json!({"role":"assistant","reasoning_content":"Look first.","reasoning":"Look first."}),
            ),
            delta(json!({"content":"I "})),
            delta(json!({"content":"look."})),
            call(json!({"index":0,"id":"c1","function":{"name":"read","arguments":""}})),
            call(json!({"index":0,"function":{"arguments":"{\"path\":"}})),
            call(json!({"index":0,"function":{"arguments":"\"hello.txt\"}"}})),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":9,
                "prompt_tokens_details":{"cached_tokens":60}}}),
        ]),
        stream(&[delta(json!({"content":"It says world."}))]),
        stream(&[delta(json!({"content":"As I said."}))]),
    ]);
    let agent = folder.agent(ProviderId::REFUSELESS, &address);
    let mut events = Vec::new();
    agent
        .run(&folder.ask("What does it say?"), &mut |e| events.push(e))
        .unwrap();
    assert_eq!(
        events[1..4],
        [
            AgentEvent::Thinking {
                text: "Look first.".into()
            },
            AgentEvent::TextDelta {
                text: "I look.".into()
            },
            AgentEvent::Usage {
                input_tokens: 40,
                output_tokens: 9,
                cache_read_tokens: 60,
                cache_write_tokens: 0,
                cumulative: false
            },
        ]
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolResult { output, is_error: false, .. } if output.contains("world"))));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Completed {
            summary: Some("It says world.".into())
        })
    );

    let id = session(&events);
    let mut again = Vec::new();
    agent
        .run_with_session(&folder.ask("Sure?"), Some(&id), &mut |e| again.push(e))
        .unwrap();
    assert_eq!(session(&again), id);
    let asked = asked.join().unwrap();
    assert!(asked[0].contains("Bearer secret-key"));
    let last = body(&asked[2]);
    let roles: Vec<&str> = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "assistant", "user"]
    );
    assert_eq!(last["messages"][3]["tool_call_id"], "c1");
    assert_eq!(last["messages"][5]["content"], "Sure?");
}

#[test]
fn a_provider_that_does_not_stream_is_understood_too() {
    let folder = Folder::new();
    let reply = |message: Value| {
        json!({"choices":[{"message":message}],"usage":{"prompt_tokens":100,"completion_tokens":9,
            "completion_tokens_details":{"reasoning_tokens":7}}})
        .to_string()
    };
    for (message, thought) in [
        (
            json!({"content":"Yes.","reasoning_content":"Compare."}),
            "Compare.",
        ),
        (json!({"content":"Yes.","reasoning":"Compare."}), "Compare."),
        (json!({"content":"Yes."}), ""),
    ] {
        let (address, asked) = server(vec![(200, reply(message))]);
        let mut events = Vec::new();
        folder
            .agent(ProviderId::OLLAMA, &address)
            .run(&folder.ask("Which?"), &mut |e| events.push(e))
            .unwrap();
        asked.join().unwrap();
        assert_eq!(
            events[1],
            AgentEvent::Thinking {
                text: thought.into()
            }
        );
        assert_eq!(texts(&events), "Yes.");
    }
}

#[test]
fn claude_streams_its_thoughts_its_text_and_its_calls() {
    let folder = Folder::new();
    std::fs::write(folder.0.join("a.txt"), "content of a\n").unwrap();
    let start = json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":3,"cache_read_input_tokens":5,"output_tokens":1}}});
    let block = |at: u64, block: Value| json!({"type":"content_block_start","index":at,"content_block":block});
    let delta =
        |at: u64, delta: Value| json!({"type":"content_block_delta","index":at,"delta":delta});
    let stop = |reason: &str| json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":20}});
    let (address, asked) = server(vec![
        stream(&[
            start.clone(),
            block(0, json!({"type":"thinking","thinking":"","signature":""})),
            delta(0, json!({"type":"thinking_delta","thinking":"Hm."})),
            delta(0, json!({"type":"signature_delta","signature":"sig"})),
            block(1, json!({"type":"text","text":""})),
            delta(1, json!({"type":"text_delta","text":"Reading."})),
            block(
                2,
                json!({"type":"tool_use","id":"t1","name":"read","input":{}}),
            ),
            delta(
                2,
                json!({"type":"input_json_delta","partial_json":"{\"path\":"}),
            ),
            delta(
                2,
                json!({"type":"input_json_delta","partial_json":"\"a.txt\"}"}),
            ),
            stop("tool_use"),
        ]),
        stream(&[
            start,
            block(0, json!({"type":"text","text":""})),
            delta(0, json!({"type":"text_delta","text":"Done."})),
            stop("end_turn"),
        ]),
    ]);
    let mut events = Vec::new();
    folder
        .agent(ProviderId::ANTHROPIC, &address)
        .run(&folder.ask("Read a"), &mut |e| events.push(e))
        .unwrap();
    assert_eq!(texts(&events), "Reading.Done.");
    assert!(events.contains(&AgentEvent::Thinking { text: "Hm.".into() }));
    assert!(events.contains(&AgentEvent::Usage {
        input_tokens: 3,
        output_tokens: 20,
        cache_read_tokens: 5,
        cache_write_tokens: 0,
        cumulative: false
    }));
    let asked = asked.join().unwrap();
    assert!(asked[0].contains("x-api-key: secret-key"));
    let second = body(&asked[1]);
    let messages = second["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"][0]["signature"], "sig");
    assert_eq!(messages[1]["content"][2]["input"], json!({"path":"a.txt"}));
    assert!(messages[1]["content"][2].get("partial_json").is_none());
    let result = &messages[2]["content"][0];
    assert!(result["content"].as_str().unwrap().contains("content of a"));
    // One place in the conversation is cached, and it is the last.
    assert_eq!(result["cache_control"]["type"], "ephemeral");
    assert!(messages[0]["content"][0].get("cache_control").is_none());
}

#[test]
fn gemini_gets_its_parts_back_as_they_came() {
    let folder = Folder::new();
    std::fs::write(folder.0.join("a.txt"), "content of a\n").unwrap();
    let parts = |parts: Value| json!({"response":{"candidates":[{"content":{"parts":parts}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"thoughtsTokenCount":4}}});
    let call =
        json!({"functionCall":{"name":"read","args":{"path":"a.txt"}},"thoughtSignature":"sig"});
    let (address, asked) = server(vec![
        stream(&[
            parts(json!([{"text":"Hm.","thought":true}])),
            parts(json!([{"text":"Rea"}])),
            parts(json!([{"text":"ding."}])),
            parts(json!([call])),
        ]),
        stream(&[parts(json!([{"text":"Done."}]))]),
    ]);
    let mut events = Vec::new();
    folder
        .agent(ProviderId::ANTIGRAVITY, &address)
        .run(&folder.ask("Read a"), &mut |e| events.push(e))
        .unwrap();
    assert_eq!(texts(&events), "Reading.Done.");
    let asked = asked.join().unwrap();
    assert!(!asked[0].contains("additionalProperties"));
    let contents = &body(&asked[1])["request"]["contents"];
    assert_eq!(
        contents[1]["parts"],
        json!([{"text":"Hm.","thought":true},{"text":"Reading."},call])
    );
    let result = &contents[2]["parts"][0]["functionResponse"];
    assert!(result["response"]["output"]
        .as_str()
        .unwrap()
        .contains("content of a"));
}

#[test]
fn a_failure_that_passes_does_not_reach_the_user_once_work_is_done() {
    let folder = Folder::new();
    let fine = json!({"choices":[{"message":{"content":"Here."}}]}).to_string();
    let call = json!({"choices":[{"message":{"content":"","tool_calls":[{"id":"c","function":{"name":"list_dir","arguments":"{}"}}]}}]}).to_string();
    let (address, asked) = server(vec![(200, call), (503, "busy".into()), (200, fine)]);
    let mut events = Vec::new();
    folder
        .agent(ProviderId::OPENAI, &address)
        .run(&folder.ask("Hi"), &mut |e| events.push(e))
        .unwrap();
    assert_eq!(texts(&events), "Here.");
    assert_eq!(asked.join().unwrap().len(), 3);

    let (address, asked) = server(vec![(429, r#"{"error":"slow down"}"#.into())]);
    let err = folder
        .agent(ProviderId::OPENAI, &address)
        .run(&folder.ask("Hi"), &mut |_| {})
        .unwrap_err();
    asked.join().unwrap();
    assert!(matches!(err, AdapterError::RateLimited { .. }), "{err:?}");
}

#[test]
fn arguments_that_are_not_json_run_nothing() {
    let folder = Folder::new();
    let call = json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"c","function":{"name":"write","arguments":"{\"path\":\"x"}}]}}]});
    let end = json!({"choices":[{"message":{"content":"Ok."}}]});
    let (address, asked) = server(vec![(200, call.to_string()), (200, end.to_string())]);
    let mut events = Vec::new();
    folder
        .agent(ProviderId::REFUSELESS, &address)
        .run(&folder.ask("Write"), &mut |e| events.push(e))
        .unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolResult { is_error: true, .. })));
    // The provider would refuse the broken call for ever after.
    let second = body(&asked.join().unwrap()[1]);
    assert_eq!(
        second["messages"][2]["tool_calls"][0]["function"]["arguments"],
        "{}"
    );
}

#[test]
fn what_the_user_says_meanwhile_and_a_picture_reach_the_model() {
    let folder = Folder::new();
    SqliteStore::open(&folder.0.join("state.db")).unwrap();
    std::fs::write(folder.0.join("shot.png"), "png").unwrap();
    let call = json!({"choices":[{"message":{"content":"","tool_calls":[{"id":"c","function":{"name":"read","arguments":"{\"path\":\"shot.png\"}"}}]}}]});
    let blind = r#"{"error":{"message":"this model has no image input"}}"#;
    let end = json!({"choices":[{"message":{"content":"Ok."}}]});
    let (address, asked) = server(vec![
        (200, call.to_string()),
        (400, blind.into()),
        (200, end.to_string()),
    ]);
    crate::inbox::enqueue_message_with_status(
        &folder.0,
        "run",
        "steer-1",
        crate::inbox::DeliveryLane::Steer,
        "Use tabs",
        true,
        1,
    )
    .unwrap();
    let _run = enter_run_context(folder.run());
    folder
        .agent(ProviderId::REFUSELESS, &address)
        .run(&folder.ask("Look"), &mut |_| {})
        .unwrap();
    let asked = asked.join().unwrap();
    let messages = body(&asked[1])["messages"].clone();
    assert_eq!(messages[4]["content"][1]["type"], "image_url");
    assert_eq!(messages[5]["content"], "Use tabs");
    // A model that cannot see goes on without the picture.
    assert!(!asked[2].contains("image_url"));
}

#[test]
fn the_user_can_stop_an_answer_that_does_not_come() {
    let folder = Folder::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let run = folder.run();
    let stop = run.cancel_flag.clone().unwrap();
    let _run = enter_run_context(run);
    let stopper = std::thread::spawn(move || {
        let socket = listener.accept().unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(3));
        drop(socket);
    });
    let began = std::time::Instant::now();
    let err = folder
        .agent(ProviderId::REFUSELESS, &address)
        .run(&folder.ask("Hi"), &mut |_| {})
        .unwrap_err();
    assert!(matches!(err, AdapterError::Cancelled), "{err:?}");
    assert!(began.elapsed() < Duration::from_secs(2));
    stopper.join().unwrap();
}

#[test]
fn a_long_conversation_loses_old_output_first() {
    let folder = Folder::new();
    let agent = folder.agent(ProviderId::REFUSELESS, "http://127.0.0.1:1");
    let talk = agent.talk().unwrap();
    let long = "ä".repeat(3000);
    let mut history = vec![
        json!({"role":"user","content":long}),
        json!({"role":"tool","tool_call_id":"a","content":long}),
        json!({"role":"assistant","content":long}),
        json!({"role":"tool","tool_call_id":"b","content":long}),
    ];
    forget_old_results(&*talk, &mut history, 1);
    let length = |at: usize| history[at]["content"].as_str().unwrap().len();
    assert!(length(1) < 500);
    assert_eq!([length(0), length(2), length(3)], [6000; 3]);
    let once = history.clone();
    forget_old_results(&*talk, &mut history, 1);
    assert_eq!(history, once);
}

#[test]
fn ollama_without_a_model_uses_the_first_one_that_is_installed() {
    let folder = Folder::new();
    let tags = json!({"models":[
        {"name":"nomic-embed-text:latest","details":{"family":"nomic-bert"}},
        {"name":"gemma4:12b","details":{"family":"gemma4"}},
        {"name":"llama3.3:latest","details":{"family":"llama"}}
    ]});
    let answer = json!({"choices":[{"message":{"content":"Yes."}}]});
    let route = |address: String| Route {
        address: Some(format!("{address}/v1")),
        key: None,
    };
    let nameless = NativeAgent::new(ProviderId::OLLAMA, None, &TimeoutsConfig::default());
    let (address, asked) = server(vec![(200, tags.to_string()), (200, answer.to_string())]);
    let mut events = Vec::new();
    let agent = nameless.clone().with_route(route(address));
    agent
        .run(&folder.ask("Hi"), &mut |e| events.push(e))
        .unwrap();
    let asked = asked.join().unwrap();
    assert!(asked[0].starts_with("GET /api/tags "), "{}", asked[0]);
    assert_eq!(body(&asked[1])["model"], "gemma4:12b");

    let (address, asked) = server(vec![(200, r#"{"models":[]}"#.into())]);
    let agent = nameless.with_route(route(address));
    let err = agent.run(&folder.ask("Hi"), &mut |_| {}).unwrap_err();
    asked.join().unwrap();
    assert!(err.to_string().contains("no model is installed"), "{err}");
}

#[test]
fn a_saved_address_gets_its_own_model_and_no_key_of_openai() {
    let folder = Folder::new();
    let answer = json!({"choices":[{"message":{"content":"Yes."}}]}).to_string();
    let (address, asked) = server(vec![(200, answer)]);
    let saved = crate::store::endpoints::Endpoint {
        id: "studio".into(),
        base_url: format!("{address}/v1"),
        model: "vendor/code".into(),
    };
    SqliteStore::open(&folder.0.join("state.db"))
        .unwrap()
        .save_endpoint(&saved)
        .unwrap();
    let _run = enter_run_context(folder.run());
    NativeAgent::new(
        ProviderId::OPENAI,
        Some(&saved.route()),
        &TimeoutsConfig::default(),
    )
    .run(&folder.ask("Hi"), &mut |_| {})
    .unwrap();
    let asked = asked.join().unwrap().remove(0);
    assert!(asked.starts_with("POST /v1/chat/completions "));
    assert!(!asked.to_ascii_lowercase().contains("authorization:"));
    assert_eq!(body(&asked)["model"], "vendor/code");
}

#[test]
fn full_access_runs_what_auto_asks_about_and_still_not_what_is_denied() {
    let call = |command: &str| {
        let arguments = json!({ "command": command }).to_string();
        json!({"choices":[{"message":{"content":"","tool_calls":[{"id":"c","function":{"name":"bash","arguments":arguments}}]}}]}).to_string()
    };
    let end = json!({"choices":[{"message":{"content":"Ok."}}]}).to_string();
    let results = |mode: &str| {
        let folder = Folder::new();
        SqliteStore::open(&folder.0.join("state.db")).unwrap();
        crate::providers::modes::save(&folder.0, "api", mode).unwrap();
        let (address, asked) = server(vec![
            (200, call("kill -l")),
            (200, call("git push --force")),
            (200, end.clone()),
        ]);
        let mut run = folder.run();
        run.permission_policy.deny_bash = vec!["git push".to_owned()];
        let _run = enter_run_context(run);
        let mut refused = Vec::new();
        folder
            .agent(ProviderId::REFUSELESS, &address)
            .run(&folder.ask("Go"), &mut |event| {
                if let AgentEvent::ToolResult { output, .. } = event {
                    // What the command itself says depends on the machine.
                    refused.push(output.starts_with("permission "));
                }
            })
            .unwrap();
        asked.join().unwrap();
        refused
    };
    assert_eq!(results("auto"), [true, true]);
    assert_eq!(results("full"), [false, true]);
}

#[test]
fn a_message_the_provider_refuses_does_not_spoil_the_session() {
    let folder = Folder::new();
    let fine = || json!({"choices":[{"message":{"content":"Yes."}}]}).to_string();
    let refusal = r#"{"error":{"message":"not like this"}}"#;
    let (address, asked) = server(vec![(200, fine()), (400, refusal.into()), (200, fine())]);
    let agent = folder.agent(ProviderId::REFUSELESS, &address);
    let mut events = Vec::new();
    agent
        .run(&folder.ask("One"), &mut |e| events.push(e))
        .unwrap();
    let id = session(&events);
    agent
        .run_with_session(&folder.ask("Bad"), Some(&id), &mut |_| {})
        .unwrap_err();
    agent
        .run_with_session(&folder.ask("Two"), Some(&id), &mut |_| {})
        .unwrap();
    let last = body(&asked.join().unwrap()[2]);
    assert!(!last.to_string().contains("Bad"));
    assert_eq!(last["messages"].as_array().unwrap().len(), 4);
}

#[test]
fn an_answer_that_breaks_off_is_tried_again_where_the_turn_stood() {
    let folder = Folder::new();
    let call = json!({"choices":[{"message":{"content":"","tool_calls":[{"id":"c","function":{"name":"list_dir","arguments":"{}"}}]}}]}).to_string();
    let half = json!({"choices":[{"delta":{"content":"The first half of the ans"}}]});
    let (address, asked) = server(vec![
        (200, call),
        (200, format!("data: {half}\n\n")),
        stream(&[json!({"choices":[{"delta":{"content":"Whole."}}]})]),
    ]);
    let agent = folder.agent(ProviderId::REFUSELESS, &address);
    let mut events = Vec::new();
    let err = agent
        .run(&folder.ask("Go"), &mut |e| events.push(e))
        .unwrap_err();
    assert!(matches!(err, AdapterError::Transient(_)), "{err:?}");
    let id = session(&events);
    // As the engine does.
    agent
        .run_with_session(&folder.ask("Go"), Some(&id), &mut |_| {})
        .unwrap();
    let last = body(&asked.join().unwrap()[2]);
    let roles = last["messages"].as_array().unwrap().iter();
    let roles: Vec<&str> = roles.map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
}

#[test]
fn after_a_stop_the_model_knows_what_ran() {
    let folder = Folder::new();
    let call = |id: &str, name: &str, arguments: Value| json!({"id":id,"function":{"name":name,"arguments":arguments.to_string()}});
    let calls = json!({"choices":[{"message":{"content":"","tool_calls":[
        call("a", "write", json!({"path":"new.txt","content":"x"})),
        call("b", "bash", json!({"command":"sleep 30"})),
        call("c", "write", json!({"path":"late.txt","content":"x"}))
    ]}}]});
    let fine = json!({"choices":[{"message":{"content":"Yes."}}]});
    let (address, asked) = server(vec![(200, calls.to_string()), (200, fine.to_string())]);
    let agent = folder.agent(ProviderId::REFUSELESS, &address);
    let run = folder.run();
    let stop = run.cancel_flag.clone().unwrap();
    let mut events = Vec::new();
    {
        let _run = enter_run_context(run);
        let err = agent.run(&folder.ask("Go"), &mut |event| {
            if matches!(&event, AgentEvent::ToolCall { name, .. } if name == "bash") {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                });
            }
            events.push(event);
        });
        assert!(matches!(err, Err(AdapterError::Cancelled)), "{err:?}");
    }
    assert!(folder.0.join("new.txt").exists() && !folder.0.join("late.txt").exists());
    agent
        .run_with_session(&folder.ask("Go on"), Some(&session(&events)), &mut |_| {})
        .unwrap();
    let messages = body(&asked.join().unwrap()[1])["messages"].clone();
    assert_eq!(messages[3]["tool_call_id"], "a");
    assert_eq!(messages[5]["content"], "The user stopped before this ran.");
    assert_eq!(messages[6]["content"], "Go on");
}

#[test]
fn a_claude_that_only_thought_leaves_nothing_behind() {
    let folder = Folder::new();
    let cut = json!({"content":[{"type":"thinking","thinking":"Hm","signature":"s"}],"stop_reason":"max_tokens"});
    let fine = json!({"content":[{"type":"text","text":"Yes."}],"stop_reason":"end_turn"});
    let (address, asked) = server(vec![(200, cut.to_string()), (200, fine.to_string())]);
    folder
        .agent(ProviderId::ANTHROPIC, &address)
        .run(&folder.ask("Go"), &mut |_| {})
        .unwrap();
    let messages = body(&asked.join().unwrap()[1])["messages"].clone();
    let roles = messages.as_array().unwrap().iter();
    assert!(roles.into_iter().all(|m| m["role"] == "user"), "{messages}");
}
