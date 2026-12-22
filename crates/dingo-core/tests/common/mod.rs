#![allow(dead_code)]

mod isolated_home;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static OFFLINE_OPENCODE_STUB: OnceLock<PathBuf> = OnceLock::new();

/// Returns a compiled cross-platform fake `opencode` executable built from
/// `tests/fixtures/offline_opencode_stub.rs`. The binary is compiled once per
/// test process with the active Rust toolchain; no shell or network is needed.
pub fn offline_opencode_stub() -> &'static Path {
    OFFLINE_OPENCODE_STUB
        .get_or_init(compile_offline_opencode_stub)
        .as_path()
}

fn compile_offline_opencode_stub() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "dingo-offline-opencode-stub-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create offline stub build dir");

    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/offline_opencode_stub.rs");
    let binary = if cfg!(windows) {
        dir.join("opencode.exe")
    } else {
        dir.join("opencode")
    };
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(&rustc)
        .arg("--edition=2021")
        .arg("--crate-name")
        .arg("offline_opencode_stub")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap_or_else(|err| panic!("failed to invoke rustc {rustc:?} for offline stub: {err}"));
    assert!(
        output.status.success(),
        "failed to compile offline opencode stub with rustc {rustc:?}:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    #[cfg(windows)]
    {
        // `resolve_cli_binary` probes `<dir>/opencode` (without `.exe`) on all platforms.
        let alias = dir.join("opencode");
        if !alias.exists() {
            fs::copy(&binary, &alias).expect("copy opencode.exe alias without extension");
        }
    }

    binary
}
