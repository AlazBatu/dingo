//! Tests that need the user's own settings or worker CLIs. Both come from the process
//! environment, so such a test runs again in a child process with a home of its own.

use std::path::PathBuf;
use std::process::Command;

const ROOT: &str = "DINGO_TEST_OWN_HOME";

/// In the child process, its home: an empty `.dingo`, and a `bin` on the `PATH` that holds
/// an offline `opencode`, which writes its arguments to `opencode.log`. In the parent process
/// it runs the test called `name` in that child and returns `None`.
pub(crate) fn enter(name: &str) -> Option<PathBuf> {
    if let Some(home) = std::env::var_os(ROOT) {
        return Some(PathBuf::from(home));
    }
    let home = std::env::temp_dir().join(format!("dingo-home-{}", uuid::Uuid::new_v4()));
    let bin = home.join("bin");
    std::fs::create_dir_all(home.join(".dingo")).expect("create home");
    std::fs::create_dir_all(&bin).expect("create bin");
    let stub = bin.join("opencode");
    std::fs::write(
        &stub,
        "#!/bin/sh\necho \"$@\" >> \"$HOME/opencode.log\"\n\
         echo '{\"type\":\"text\",\"part\":{\"type\":\"text\",\"text\":\"done\"}}'\n\
         echo '{\"type\":\"step_finish\",\"part\":{\"reason\":\"stop\"}}'\n",
    )
    .expect("write stub");
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod stub");
    let status = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", name])
        .env("HOME", &home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env(ROOT, &home)
        .status()
        .expect("run child test");
    let _ = std::fs::remove_dir_all(&home);
    assert!(status.success(), "child test failed: {status:?}");
    None
}
