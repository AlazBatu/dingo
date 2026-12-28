//! The daemon keeps a CLI open for each session, and each one takes several files. macOS starts a
//! program with room for 256.

#![cfg(unix)]

#[path = "common/isolated_home.rs"]
mod isolated_home;

use std::fs::File;
use std::process::Command;
use std::time::{Duration, Instant};

use dingo_core::server::{run_server, socket_path};

const INSIDE: &str = "DINGO_TEST_FEW_FILES";

#[test]
fn the_daemon_has_room_for_more_files_than_the_system_gives_it() {
    if std::env::var_os(INSIDE).is_none() {
        let me = std::env::current_exe().unwrap();
        let few = "ulimit -S -n 256 && exec \"$0\" --exact the_daemon_has_room_for_more_files_than_the_system_gives_it";
        let out = Command::new("/bin/sh")
            .args(["-c", few])
            .arg(me)
            .env(INSIDE, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        return;
    }
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let data = std::env::temp_dir().join(format!("dg-files-{short}"));
    let server_dir = data.clone();
    std::thread::spawn(move || run_server(&server_dir));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket_path(&data).exists() {
        assert!(Instant::now() < deadline, "the daemon did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let files: Result<Vec<File>, _> = (0..1000).map(|_| File::open("/dev/null")).collect();
    let _ = std::fs::remove_dir_all(&data);
    assert!(files.is_ok(), "{:?}", files.err());
}
