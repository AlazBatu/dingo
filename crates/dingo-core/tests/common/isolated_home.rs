//! Points `HOME` at an empty per-process directory before any test runs, so no test reads
//! or runs what the developer keeps in the real `~/.dingo`, and drops `DINGO_RUN_ID`, so tests
//! behave the same when an agent runs them. It also turns off `core.autocrlf`, which Git for
//! Windows switches on, so a file that git writes back is the file a test committed. Include it
//! once per test binary.
//!
//! The test harness has no global setup, so this uses the platform's initializer section,
//! which runs while the process still has one thread.

/// Set for child processes too: a test that re-runs itself picks its own `HOME`.
const ISOLATED: &str = "DINGO_TEST_HOME_ISOLATED";

extern "C" fn isolate_home() {
    if std::env::var_os(ISOLATED).is_some() {
        return;
    }
    let home = std::env::temp_dir().join(format!("dingo-test-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::env::set_var(ISOLATED, "1");
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    std::env::remove_var("DINGO_RUN_ID");
    std::env::set_var("GIT_CONFIG_COUNT", "1");
    std::env::set_var("GIT_CONFIG_KEY_0", "core.autocrlf");
    std::env::set_var("GIT_CONFIG_VALUE_0", "false");
}

#[used]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(target_os = "linux", link_section = ".init_array")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
static ISOLATE_HOME: extern "C" fn() = isolate_home;
