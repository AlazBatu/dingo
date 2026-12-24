//! Streams mono signed 16-bit little endian PCM at 16 kHz to stdout, the same interface as the
//! Swift helper for macOS in `desktop/meeting-capture`. Never writes audio to disk.
//!
//! Windows has no signal that asks a program to end, so recording stops when stdin closes. That
//! also ends it when Dingo itself is gone.
//!
//! Exit codes: 0 ok, 2 unsupported system, 4 bad arguments, 5 no device or capture failed,
//! 6 permission denied.

// The sound functions are built and tested everywhere, but only Windows records with them.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod capture;
mod pcm;

const BAD_ARGUMENTS: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Microphone,
    /// What the computer plays on its default output device.
    System,
}

#[derive(Debug, PartialEq)]
enum Request {
    Check,
    Record(Source),
}

fn parse(args: &[String]) -> Option<Request> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["--check", ..] => Some(Request::Check),
        ["--mode", "mic", ..] => Some(Request::Record(Source::Microphone)),
        ["--mode", "system", ..] => Some(Request::Record(Source::System)),
        _ => None,
    }
}

#[cfg(not(windows))]
mod capture {
    const UNSUPPORTED_SYSTEM: i32 = 2;

    pub fn check() -> i32 {
        UNSUPPORTED_SYSTEM
    }

    pub fn record(_: super::Source) -> i32 {
        UNSUPPORTED_SYSTEM
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(match parse(&args) {
        Some(Request::Check) => capture::check(),
        Some(Request::Record(source)) => capture::record(source),
        None => BAD_ARGUMENTS,
    });
}

#[test]
fn reads_the_arguments_of_the_macos_helper() {
    let parse = |line: &str| parse(&line.split(' ').map(str::to_owned).collect::<Vec<_>>());
    assert_eq!(parse("--check"), Some(Request::Check));
    assert_eq!(
        parse("--mode mic"),
        Some(Request::Record(Source::Microphone))
    );
    assert_eq!(
        parse("--mode system"),
        Some(Request::Record(Source::System))
    );
    for bad in ["", "--mode", "--mode speaker", "mic"] {
        assert_eq!(parse(bad), None, "{bad}");
    }
}
