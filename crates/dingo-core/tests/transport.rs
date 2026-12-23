use std::io::{BufRead, BufReader, Write};
use std::thread;
use std::time::Duration;

use dingo_core::transport::{LocalListener, LocalStream};

/// `is_daemon_running` connects and hangs up, and the request follows at once. On Windows, when
/// that client was gone before the server looked, the pipe disappeared until the next `accept`.
#[test]
fn a_client_that_hangs_up_does_not_hide_the_listener_from_the_next_one() {
    let dir = std::env::temp_dir().join(format!("dingo-pipe-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("d.sock");
    let listener = LocalListener::bind(&path).unwrap();
    drop(LocalStream::connect(&path).unwrap());

    thread::spawn(move || loop {
        let Ok(mut stream) = listener.accept() else {
            // A busy machine can leave this much time before the next `accept`.
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        let mut line = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        if reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            let _ = stream.write_all(line.as_bytes());
        }
    });
    thread::sleep(Duration::from_millis(300));

    let mut stream = LocalStream::connect(&path).expect("the listener is still there");
    stream.write_all(b"ping\n").unwrap();
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).unwrap();
    assert_eq!(answer, "ping\n");
    let _ = std::fs::remove_dir_all(dir);
}
