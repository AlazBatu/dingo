//! The parts of a long meeting go to the session that a message starts: the prompt names the files
//! in its own folder, and they go with it. The requests are the JSON that a client sends.

#![cfg(unix)]

#[path = "common/isolated_home.rs"]
mod isolated_home;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dingo_core::server::{run_server, socket_path};
use dingo_core::store::SqliteStore;
use serde_json::{json, Value};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn connect(data: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(socket_path(data)) {
            Ok(stream) => return stream,
            Err(err) => assert!(Instant::now() < deadline, "connect to daemon: {err}"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `request` and returns the first answer to it of the kind `wanted`, or the error.
fn ask(data: &Path, mut request: Value, wanted: &str) -> Value {
    let stream = connect(data);
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    request["req_id"] = json!("mine");
    writeln!(&stream, "{request}").unwrap();
    for line in BufReader::new(&stream).lines() {
        let answer: Value = serde_json::from_str(&line.expect("an answer")).unwrap();
        let kind = &answer["type"];
        if answer["req_id"] == "mine" && (kind == wanted || kind == "error") {
            return answer;
        }
    }
    panic!("the daemon closed the connection");
}

#[test]
fn the_parts_of_a_meeting_move_to_the_session_and_go_with_it() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let dir = TempDir(std::env::temp_dir().join(format!("dg-parts-{short}")));
    let (repo, data, bin) = (dir.0.join("repo"), dir.0.join("data"), dir.0.join("bin"));
    for folder in [&repo, &data, &bin] {
        fs::create_dir_all(folder).unwrap();
    }
    let stub = bin.join("opencode");
    fs::write(&stub, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin).chain(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    std::env::set_var("DINGO_HOME", &data);
    drop(SqliteStore::open(&data.join("state.db")).unwrap());
    let server_dir = data.clone();
    std::thread::spawn(move || run_server(&server_dir));

    let draft = uuid::Uuid::new_v4().to_string();
    let waiting = data.join("attachments").join(&draft);
    fs::create_dir_all(&waiting).unwrap();
    fs::write(waiting.join("1.md"), "Part 1").unwrap();
    fs::write(waiting.join("2.md"), "Part 2").unwrap();
    let prompt = format!(
        "> 1. {0}/1.md\n> 2. {0}/2.md\n\nSummarize",
        waiting.display()
    );
    let start = |draft: &str| {
        json!({
            "cmd": "start", "project_root": repo, "prompt": prompt, "provider": "opencode",
            "watchdog": null, "no_review": true, "auto_merge": false, "role_name": "hunter",
            "meeting_draft": draft,
        })
    };

    let refused = ask(&data, start("../draft"), "started");
    assert_eq!(refused["type"], "error", "{refused}");
    assert!(waiting.join("1.md").exists());

    let started = ask(&data, start(&draft), "started");
    assert_eq!(started["type"], "started", "{started}");
    let run_id = started["run_id"].as_str().unwrap();
    let own = data.join("attachments").join(run_id);
    let store = SqliteStore::open(&data.join("state.db")).unwrap();
    let kept = store.get_run(run_id).unwrap().unwrap().prompt;
    for (name, text) in [("1.md", "Part 1"), ("2.md", "Part 2")] {
        let file = own.join(name);
        assert!(kept.contains(&file.display().to_string()), "{kept}");
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }
    assert!(!kept.contains(&draft), "{kept}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while waiting.exists() {
        assert!(Instant::now() < deadline, "a second copy stays behind");
        std::thread::sleep(Duration::from_millis(20));
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    while !store.get_run(run_id).unwrap().unwrap().status.is_terminal() {
        assert!(Instant::now() < deadline, "the agent does not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    let delete = json!({ "cmd": "delete_run", "run_id": run_id, "force": true });
    let stream = connect(&data);
    let deadline = Instant::now() + Duration::from_secs(10);
    while own.exists() {
        assert!(Instant::now() < deadline, "the parts outlive their session");
        // The daemon refuses for a moment, until it has let go of the run that just ended.
        writeln!(&stream, "{delete}").unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
}
