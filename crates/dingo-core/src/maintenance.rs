//! Proactive maintenance check discovery, scheduling, history, and execution.
//!
//! Discovers language-appropriate test, dependency, and quality checks from
//! project manifests, persists custom schedules in `.dingo/maintenance.toml`,
//! tracks execution history under `<data_dir>/maintenance/<hash>.json`, and
//! runs scheduled checks with process-group timeout enforcement.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::clock;
use crate::process::{run_command_capture, RunCommandOptions};
use crate::schedule::{self, CronSpec};
use crate::trust::{approve_project_file, read_approved_project_file, TrustKind};

const MAX_OUTPUT_TAIL_BYTES: usize = 4000;
const MAX_SUMMARY_DETAIL_CHARS: usize = 140;

const DEFAULT_TESTS_CRON: &str = "0 3 * * *";
const DEFAULT_QUALITY_CRON: &str = "0 4 * * *";
const DEFAULT_DEPENDENCIES_CRON: &str = "0 5 * * 1";

/// High-level category for a proactive maintenance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceCategory {
    Tests,
    Dependencies,
    Quality,
}

impl MaintenanceCategory {
    /// Returns the canonical snake_case identifier for this category.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tests => "tests",
            Self::Dependencies => "dependencies",
            Self::Quality => "quality",
        }
    }

    /// Parses a category string (case-insensitive, trimmed).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tests" => Ok(Self::Tests),
            "dependencies" => Ok(Self::Dependencies),
            "quality" => Ok(Self::Quality),
            other => Err(format!(
                "invalid maintenance category '{other}'; expected one of: tests, dependencies, quality"
            )),
        }
    }
}

impl fmt::Display for MaintenanceCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MaintenanceCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn default_enabled() -> bool {
    true
}

/// Definition of a single scheduled maintenance check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceCheck {
    pub id: String,
    pub name: String,
    pub category: MaintenanceCategory,
    pub command: String,
    pub schedule: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

/// Project-level maintenance configuration stored in `.dingo/maintenance.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceConfig {
    #[serde(default)]
    pub checks: Vec<MaintenanceCheck>,
}

/// Outcome of a single maintenance check execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceCheckResult {
    pub check_id: String,
    pub check_name: String,
    pub category: MaintenanceCategory,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub summary: String,
    pub output_tail: String,
    pub ran_at_ms: i64,
}

/// Computed schedule state and latest outcome for a maintenance check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceStatusItem {
    pub check: MaintenanceCheck,
    pub next_run_unix: Option<i64>,
    pub due: bool,
    pub last_result: Option<MaintenanceCheckResult>,
}

struct CheckTemplate {
    id: &'static str,
    name: &'static str,
    category: MaintenanceCategory,
    command: &'static str,
    schedule: &'static str,
    description: &'static str,
}

const RUST_CHECKS: &[CheckTemplate] = &[
    CheckTemplate {
        id: "cargo-test",
        name: "Cargo Test",
        category: MaintenanceCategory::Tests,
        command: "cargo test --workspace",
        schedule: DEFAULT_TESTS_CRON,
        description: "Run all Rust workspace unit and integration tests",
    },
    CheckTemplate {
        id: "cargo-clippy",
        name: "Cargo Clippy",
        category: MaintenanceCategory::Quality,
        command: "cargo clippy --workspace --all-targets",
        schedule: DEFAULT_QUALITY_CRON,
        description: "Run Clippy lints across all Rust workspace targets",
    },
    CheckTemplate {
        id: "cargo-fmt",
        name: "Cargo Format Check",
        category: MaintenanceCategory::Quality,
        command: "cargo fmt --check",
        schedule: DEFAULT_QUALITY_CRON,
        description: "Verify Rust formatting matches rustfmt rules",
    },
    CheckTemplate {
        id: "cargo-tree-duplicates",
        name: "Cargo Duplicate Dependencies",
        category: MaintenanceCategory::Dependencies,
        command: "cargo tree --duplicates",
        schedule: DEFAULT_DEPENDENCIES_CRON,
        description: "Inspect duplicate crate versions in the Cargo dependency graph",
    },
];

const NODE_CHECKS: &[CheckTemplate] = &[
    CheckTemplate {
        id: "npm-test",
        name: "NPM Test",
        category: MaintenanceCategory::Tests,
        command: "npm test",
        schedule: DEFAULT_TESTS_CRON,
        description: "Run the Node.js project test suite",
    },
    CheckTemplate {
        id: "npm-audit",
        name: "NPM Audit",
        category: MaintenanceCategory::Dependencies,
        command: "npm audit --audit-level=moderate",
        schedule: DEFAULT_DEPENDENCIES_CRON,
        description: "Check npm dependencies for moderate or higher advisories",
    },
    CheckTemplate {
        id: "npm-outdated",
        name: "NPM Outdated",
        category: MaintenanceCategory::Dependencies,
        command: "npm outdated",
        schedule: DEFAULT_DEPENDENCIES_CRON,
        description: "Check for outdated npm packages",
    },
];

const PYTHON_CHECKS: &[CheckTemplate] = &[
    CheckTemplate {
        id: "pytest",
        name: "Pytest",
        category: MaintenanceCategory::Tests,
        command: "pytest",
        schedule: DEFAULT_TESTS_CRON,
        description: "Run the Python test suite with pytest",
    },
    CheckTemplate {
        id: "ruff-check",
        name: "Ruff Check",
        category: MaintenanceCategory::Quality,
        command: "ruff check .",
        schedule: DEFAULT_QUALITY_CRON,
        description: "Lint Python files with Ruff",
    },
];

const GO_CHECKS: &[CheckTemplate] = &[
    CheckTemplate {
        id: "go-test",
        name: "Go Test",
        category: MaintenanceCategory::Tests,
        command: "go test ./...",
        schedule: DEFAULT_TESTS_CRON,
        description: "Run Go tests across all packages",
    },
    CheckTemplate {
        id: "go-vet",
        name: "Go Vet",
        category: MaintenanceCategory::Quality,
        command: "go vet ./...",
        schedule: DEFAULT_QUALITY_CRON,
        description: "Run go vet static checks across all packages",
    },
];

fn push_templates(out: &mut Vec<MaintenanceCheck>, templates: &[CheckTemplate]) {
    for tpl in templates {
        out.push(MaintenanceCheck {
            id: tpl.id.to_owned(),
            name: tpl.name.to_owned(),
            category: tpl.category,
            command: tpl.command.to_owned(),
            schedule: tpl.schedule.to_owned(),
            enabled: true,
            description: tpl.description.to_owned(),
        });
    }
}

/// Inspects `project_root` for language manifests and returns default
/// maintenance checks for each detected ecosystem.
pub fn detect_maintenance_checks(project_root: &Path) -> Vec<MaintenanceCheck> {
    let mut checks = Vec::new();
    if project_root.join("Cargo.toml").is_file() {
        push_templates(&mut checks, RUST_CHECKS);
    }
    if project_root.join("package.json").is_file() {
        let has_test = crate::sandbox::read_file(project_root.join("package.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .is_some_and(|pkg| {
                pkg["scripts"]["test"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
            });
        let locked = ["package-lock.json", "npm-shrinkwrap.json"]
            .iter()
            .any(|name| project_root.join(name).is_file());
        for template in NODE_CHECKS {
            if (template.id == "npm-test" && !has_test) || (template.id == "npm-audit" && !locked) {
                continue;
            }
            push_templates(&mut checks, std::slice::from_ref(template));
        }
    }
    if project_root.join("pyproject.toml").is_file() || project_root.join("pytest.ini").is_file() {
        push_templates(&mut checks, PYTHON_CHECKS);
    }
    if project_root.join("go.mod").is_file() {
        push_templates(&mut checks, GO_CHECKS);
    }
    checks
}

/// Returns `<project_root>/.dingo/maintenance.toml`.
pub fn maintenance_config_path(project_root: &Path) -> PathBuf {
    project_root.join(".dingo").join("maintenance.toml")
}

/// Loads `.dingo/maintenance.toml`, falling back to [`detect_maintenance_checks`]
/// when the config file does not exist.
pub fn load_maintenance_config(project_root: &Path) -> Result<MaintenanceConfig, String> {
    let path = maintenance_config_path(project_root);
    let raw = match crate::sandbox::read_text(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(MaintenanceConfig {
                checks: detect_maintenance_checks(project_root),
            });
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    parse_maintenance_config(&raw, &path)
}

fn parse_maintenance_config(raw: &str, path: &Path) -> Result<MaintenanceConfig, String> {
    toml::from_str(raw).map_err(|e| {
        format!(
            "invalid {}: {}",
            path.display(),
            crate::parse_error::toml(raw, &e)
        )
    })
}

/// [`load_maintenance_config`] for running its checks: an error unless the user approved the
/// file, since each check is a shell command. The detected defaults need no approval.
pub fn load_approved_maintenance_config(
    project_root: &Path,
    data_dir: &Path,
) -> Result<MaintenanceConfig, String> {
    match read_approved_project_file(data_dir, TrustKind::Maintenance, project_root)? {
        Some(raw) => parse_maintenance_config(&raw, &maintenance_config_path(project_root)),
        None => Ok(MaintenanceConfig {
            checks: detect_maintenance_checks(project_root),
        }),
    }
}

/// [`save_maintenance_config`] for checks the user submitted, which approves the file.
pub fn save_approved_maintenance_config(
    project_root: &Path,
    data_dir: &Path,
    config: &MaintenanceConfig,
) -> Result<(), String> {
    save_maintenance_config(project_root, config)?;
    approve_project_file(
        data_dir,
        TrustKind::Maintenance,
        project_root,
        None,
        clock::now_ms(),
    )
    .map(|_| ())
    .map_err(|e| format!("cannot approve maintenance checks: {e}"))
}

/// Validates every cron schedule in `config` and writes `.dingo/maintenance.toml`
/// atomically, creating parent directories if needed.
pub fn save_maintenance_config(
    project_root: &Path,
    config: &MaintenanceConfig,
) -> Result<(), String> {
    for check in &config.checks {
        schedule::parse(&check.schedule).map_err(|e| {
            format!(
                "invalid cron schedule '{}' for check '{}': {e}",
                check.schedule, check.id
            )
        })?;
    }
    let serialized = toml::to_string_pretty(config)
        .map_err(|e| format!("cannot serialize maintenance config: {e}"))?;
    let path = maintenance_config_path(project_root);
    write_atomic(&path, &serialized).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn project_key(project_root: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        fnv1a_hex(project_root.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        fnv1a_hex(project_root.to_string_lossy().as_bytes())
    }
}

/// Returns `<data_dir>/maintenance/<fnv1a-hash>.json` so history stays out of
/// the project repository.
pub fn maintenance_history_path(data_dir: &Path, project_root: &Path) -> PathBuf {
    data_dir
        .join("maintenance")
        .join(format!("{}.json", project_key(project_root)))
}

/// Loads recorded check results for `project_root`. Returns an empty vector
/// when no history file exists or when the file cannot be parsed.
pub fn load_maintenance_history(
    data_dir: &Path,
    project_root: &Path,
) -> Vec<MaintenanceCheckResult> {
    let path = maintenance_history_path(data_dir, project_root);
    let Ok(raw) = crate::sandbox::read_text(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Appends `result` to the project's maintenance history, retaining at most the
/// newest `max_entries` records, and writes the file atomically.
pub fn record_maintenance_result(
    data_dir: &Path,
    project_root: &Path,
    result: MaintenanceCheckResult,
    max_entries: usize,
) -> Result<(), String> {
    let mut history = load_maintenance_history(data_dir, project_root);
    history.push(result);
    if history.len() > max_entries {
        let excess = history.len() - max_entries;
        history.drain(..excess);
    }
    let serialized = serde_json::to_string_pretty(&history)
        .map_err(|e| format!("cannot serialize maintenance history: {e}"))?;
    let path = maintenance_history_path(data_dir, project_root);
    write_atomic(&path, &serialized).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn latest_result_for(
    check_id: &str,
    history: &[MaintenanceCheckResult],
) -> Option<MaintenanceCheckResult> {
    history
        .iter()
        .enumerate()
        .filter(|(_, item)| item.check_id == check_id)
        .max_by_key(|(idx, item)| (item.ran_at_ms, *idx))
        .map(|(_, item)| item.clone())
}

/// Computes `next_run_unix`, `due`, and `last_result` for each check at `now_unix_secs`.
pub fn compute_maintenance_status(
    checks: &[MaintenanceCheck],
    history: &[MaintenanceCheckResult],
    now_unix_secs: i64,
) -> Vec<MaintenanceStatusItem> {
    checks
        .iter()
        .map(|check| {
            let spec: Option<CronSpec> = schedule::parse(&check.schedule).ok();
            let next_run_unix = spec.as_ref().and_then(|s| s.next_after(now_unix_secs));
            let last_result = latest_result_for(&check.id, history);
            let due = check.enabled
                && match (&spec, &last_result) {
                    (Some(_), None) => true,
                    (Some(s), Some(last)) => s
                        .next_after(last.ran_at_ms.div_euclid(1000))
                        .is_some_and(|next| next <= now_unix_secs),
                    (None, _) => false,
                };
            MaintenanceStatusItem {
                check: check.clone(),
                next_run_unix,
                due,
                last_result,
            }
        })
        .collect()
}

/// Executes `check.command` via `sh -c` in `project_root` with stdin nulled,
/// capturing stdout+stderr and enforcing `timeout_secs`.
pub fn run_maintenance_check(
    project_root: &Path,
    check: &MaintenanceCheck,
    timeout_secs: u64,
) -> MaintenanceCheckResult {
    let mut cmd = crate::process::shell_command(&check.command);
    cmd.current_dir(project_root);

    let options = RunCommandOptions {
        wall_timeout: Some(Duration::from_secs(timeout_secs)),
        ..RunCommandOptions::default()
    };

    let ran_at_ms = clock::now_ms();

    match run_command_capture(cmd, &options, None) {
        Ok(out) => {
            let duration_ms = out.duration.as_millis().min(u128::from(u64::MAX)) as u64;
            let passed = out.success();
            let exit_code = if out.timed_out { None } else { out.exit_code };
            let combined = combine_streams(&out.stdout, &out.stderr);
            let output_tail = truncate_tail_utf8(&combined, MAX_OUTPUT_TAIL_BYTES);
            let summary = build_summary(
                &check.name,
                passed,
                out.timed_out,
                timeout_secs,
                exit_code,
                duration_ms,
                &output_tail,
            );

            MaintenanceCheckResult {
                check_id: check.id.clone(),
                check_name: check.name.clone(),
                category: check.category,
                command: check.command.clone(),
                passed,
                exit_code,
                duration_ms,
                summary,
                output_tail,
                ran_at_ms,
            }
        }
        Err(err) => {
            let err_text = err.to_string();
            let output_tail = truncate_tail_utf8(&err_text, MAX_OUTPUT_TAIL_BYTES);
            let detail = single_line_excerpt(&output_tail, MAX_SUMMARY_DETAIL_CHARS);
            let summary = format!("{} failed to start: {detail}", check.name);
            MaintenanceCheckResult {
                check_id: check.id.clone(),
                check_name: check.name.clone(),
                category: check.category,
                command: check.command.clone(),
                passed: false,
                exit_code: None,
                duration_ms: 0,
                summary,
                output_tail,
                ran_at_ms,
            }
        }
    }
}

fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{}\n{}", stdout.trim_end_matches('\n'), stderr),
    }
}

fn truncate_tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    input[start..].to_owned()
}

fn single_line_excerpt(text: &str, max_chars: usize) -> String {
    let last_non_empty = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let collapsed: String = last_non_empty
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut clipped: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(3))
            .collect();
        clipped.push_str("...");
        clipped
    }
}

fn build_summary(
    name: &str,
    passed: bool,
    timed_out: bool,
    timeout_secs: u64,
    exit_code: Option<i32>,
    duration_ms: u64,
    output_tail: &str,
) -> String {
    if timed_out {
        return format!("{name} timed out after {timeout_secs}s");
    }
    if passed {
        return format!("{name} passed ({duration_ms}ms)");
    }
    let detail = single_line_excerpt(output_tail, MAX_SUMMARY_DETAIL_CHARS);
    match (exit_code, detail.is_empty()) {
        (Some(code), true) => format!("{name} failed (exit {code})"),
        (Some(code), false) => format!("{name} failed (exit {code}): {detail}"),
        (None, true) => format!("{name} failed (terminated by signal)"),
        (None, false) => format!("{name} failed (terminated by signal): {detail}"),
    }
}

/// Writes `contents` to `path` via a sibling temporary file + `sync_all` + `rename`.
fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path '{}' has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("maintenance");
    let temp = parent.join(format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        handle.write_all(contents.as_bytes())?;
        handle.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dingo-maintenance-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_check(id: &str, command: &str, schedule: &str, enabled: bool) -> MaintenanceCheck {
        MaintenanceCheck {
            id: id.to_owned(),
            name: format!("Check {id}"),
            category: MaintenanceCategory::Tests,
            command: command.to_owned(),
            schedule: schedule.to_owned(),
            enabled,
            description: "sample check".to_owned(),
        }
    }

    fn sample_result(check_id: &str, ran_at_ms: i64, passed: bool) -> MaintenanceCheckResult {
        MaintenanceCheckResult {
            check_id: check_id.to_owned(),
            check_name: format!("Check {check_id}"),
            category: MaintenanceCategory::Tests,
            command: "true".to_owned(),
            passed,
            exit_code: Some(if passed { 0 } else { 1 }),
            duration_ms: 12,
            summary: if passed {
                "passed".to_owned()
            } else {
                "failed".to_owned()
            },
            output_tail: String::new(),
            ran_at_ms,
        }
    }

    #[test]
    fn category_roundtrip_and_parse_errors() {
        for (cat, expected) in [
            (MaintenanceCategory::Tests, "tests"),
            (MaintenanceCategory::Dependencies, "dependencies"),
            (MaintenanceCategory::Quality, "quality"),
        ] {
            assert_eq!(cat.as_str(), expected);
            assert_eq!(cat.to_string(), expected);
            assert_eq!(MaintenanceCategory::parse(expected).unwrap(), cat);
            assert_eq!(
                MaintenanceCategory::parse(&format!("  {}  ", expected.to_uppercase())).unwrap(),
                cat
            );
            let json = serde_json::to_string(&cat).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            let decoded: MaintenanceCategory = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, cat);
        }
        assert!(MaintenanceCategory::parse("unknown").is_err());
        assert!(MaintenanceCategory::parse("").is_err());
    }

    #[test]
    fn detect_rust_project_checks() {
        let dir = TempDir::new("rust");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();

        let checks = detect_maintenance_checks(dir.path());
        let commands: Vec<&str> = checks.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(
            commands,
            vec![
                "cargo test --workspace",
                "cargo clippy --workspace --all-targets",
                "cargo fmt --check",
                "cargo tree --duplicates",
            ]
        );
        for check in &checks {
            assert!(check.enabled);
            assert!(schedule::parse(&check.schedule).is_ok());
        }
    }

    #[test]
    fn detect_node_python_and_go_checks() {
        let node_dir = TempDir::new("node");
        fs::write(node_dir.path().join("package.json"), "{}").unwrap();
        let available = detect_maintenance_checks(node_dir.path());
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].id, "npm-outdated");
        fs::write(
            node_dir.path().join("package.json"),
            r#"{"scripts":{"test":"vitest"}}"#,
        )
        .unwrap();
        fs::write(node_dir.path().join("package-lock.json"), "{}").unwrap();
        let node_cmds: Vec<String> = detect_maintenance_checks(node_dir.path())
            .into_iter()
            .map(|c| c.command)
            .collect();
        assert_eq!(
            node_cmds,
            vec![
                "npm test",
                "npm audit --audit-level=moderate",
                "npm outdated"
            ]
        );

        let py_dir = TempDir::new("python");
        fs::write(
            py_dir.path().join("pyproject.toml"),
            "[project]\nname = \"x\"\n",
        )
        .unwrap();
        fs::write(py_dir.path().join("pytest.ini"), "[pytest]\n").unwrap();
        let py_cmds: Vec<String> = detect_maintenance_checks(py_dir.path())
            .into_iter()
            .map(|c| c.command)
            .collect();
        assert_eq!(py_cmds, vec!["pytest", "ruff check ."]);

        let go_dir = TempDir::new("go");
        fs::write(go_dir.path().join("go.mod"), "module example.com/demo\n").unwrap();
        let go_cmds: Vec<String> = detect_maintenance_checks(go_dir.path())
            .into_iter()
            .map(|c| c.command)
            .collect();
        assert_eq!(go_cmds, vec!["go test ./...", "go vet ./..."]);

        let empty_dir = TempDir::new("empty");
        assert!(detect_maintenance_checks(empty_dir.path()).is_empty());
    }

    #[test]
    fn config_save_load_roundtrip_and_fallback() {
        let dir = TempDir::new("cfg");
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        // Missing file falls back to manifest detection without creating a file.
        let fallback = load_maintenance_config(dir.path()).expect("fallback config");
        assert_eq!(fallback.checks.len(), 4);
        assert!(!maintenance_config_path(dir.path()).exists());

        let custom = MaintenanceConfig {
            checks: vec![
                sample_check("unit", "cargo test", "15 2 * * *", true),
                sample_check("audit", "cargo audit", "0 6 * * 1", false),
            ],
        };
        save_maintenance_config(dir.path(), &custom).expect("save custom config");
        assert!(maintenance_config_path(dir.path()).exists());

        let loaded = load_maintenance_config(dir.path()).expect("load saved config");
        assert_eq!(loaded, custom);
    }

    #[test]
    fn config_save_rejects_invalid_cron_without_writing() {
        let dir = TempDir::new("bad-cron");
        let invalid = MaintenanceConfig {
            checks: vec![sample_check("broken", "echo hi", "not a cron", true)],
        };
        let err = save_maintenance_config(dir.path(), &invalid).unwrap_err();
        assert!(err.contains("broken"));
        assert!(!maintenance_config_path(dir.path()).exists());
    }

    #[test]
    fn history_persists_outside_repo_and_caps_max_entries() {
        let data_dir = TempDir::new("data");
        let project_a = TempDir::new("proj-a");
        let project_b = TempDir::new("proj-b");

        let path_a = maintenance_history_path(data_dir.path(), project_a.path());
        let path_b = maintenance_history_path(data_dir.path(), project_b.path());
        assert!(path_a.starts_with(data_dir.path().join("maintenance")));
        assert_eq!(path_a.extension().and_then(|e| e.to_str()), Some("json"));
        assert_ne!(path_a, path_b);
        assert!(load_maintenance_history(data_dir.path(), project_a.path()).is_empty());

        for i in 1..=5 {
            record_maintenance_result(
                data_dir.path(),
                project_a.path(),
                sample_result("c1", i * 1_000, i % 2 == 0),
                3,
            )
            .expect("record result");
        }

        let history = load_maintenance_history(data_dir.path(), project_a.path());
        assert_eq!(history.len(), 3);
        let timestamps: Vec<i64> = history.iter().map(|r| r.ran_at_ms).collect();
        assert_eq!(timestamps, vec![3_000, 4_000, 5_000]);

        // Zero cap clears history cleanly.
        record_maintenance_result(
            data_dir.path(),
            project_a.path(),
            sample_result("c1", 6_000, true),
            0,
        )
        .expect("record zero cap");
        assert!(load_maintenance_history(data_dir.path(), project_a.path()).is_empty());
    }

    #[test]
    fn compute_maintenance_status_handles_due_not_due_disabled_and_invalid() {
        // 2020-01-01 00:00:00 UTC = 1_577_836_800
        let midnight = 1_577_836_800i64;
        let checks = vec![
            sample_check("never-ran", "true", "0 3 * * *", true),
            sample_check("already-ran", "true", "0 3 * * *", true),
            sample_check("now-due", "true", "0 3 * * *", true),
            sample_check("disabled", "true", "0 3 * * *", false),
            sample_check("bad-cron", "true", "invalid", true),
        ];

        let three_am = midnight + 3 * 3600;
        let history = vec![
            // Older and newer results out of order to verify latest-by-timestamp selection.
            sample_result("already-ran", three_am * 1000, false),
            sample_result("already-ran", (three_am + 60) * 1000, true),
            // Last ran at midnight; next schedule (03:00) <= 03:05 -> due.
            sample_result("now-due", midnight * 1000, true),
        ];

        let now = three_am + 5 * 60; // 03:05:00 UTC
        let items = compute_maintenance_status(&checks, &history, now);
        assert_eq!(items.len(), 5);

        let expected_next = Some(midnight + 86_400 + 3 * 3600);

        // never-ran: enabled, no prior run -> due.
        assert!(items[0].due);
        assert_eq!(items[0].next_run_unix, expected_next);
        assert!(items[0].last_result.is_none());

        // already-ran: ran at 03:01, next run is tomorrow 03:00 -> not due; picks latest passed=true.
        assert!(!items[1].due);
        assert_eq!(items[1].next_run_unix, expected_next);
        assert_eq!(items[1].last_result.as_ref().map(|r| r.passed), Some(true));

        // now-due: ran at 00:00, 03:00 <= 03:05 -> due.
        assert!(items[2].due);
        assert_eq!(items[2].next_run_unix, expected_next);

        // disabled: never due even with no history.
        assert!(!items[3].due);
        assert_eq!(items[3].next_run_unix, expected_next);

        // bad-cron: unparseable schedule -> no next_run and not due.
        assert!(!items[4].due);
        assert_eq!(items[4].next_run_unix, None);
    }

    #[test]
    fn run_maintenance_check_captures_success_and_failure() {
        let dir = TempDir::new("run");
        let fixed_ms = 1_700_000_000_123i64;
        let source = Arc::new(clock::FixedClock::new(fixed_ms, 0));
        let ok_command = if cfg!(windows) {
            "echo hello-stdout & echo hello-stderr 1>&2"
        } else {
            "echo hello-stdout && echo hello-stderr >&2"
        };
        let fail_command = if cfg!(windows) {
            "echo bad news 1>&2 & exit 7"
        } else {
            "echo bad news >&2; exit 7"
        };

        clock::with_time_source(source, || {
            let ok_check = sample_check("ok", ok_command, "* * * * *", true);
            let ok_res = run_maintenance_check(dir.path(), &ok_check, 10);
            assert!(ok_res.passed);
            assert_eq!(ok_res.exit_code, Some(0));
            assert_eq!(ok_res.ran_at_ms, fixed_ms);
            assert!(ok_res.output_tail.contains("hello-stdout"));
            assert!(ok_res.output_tail.contains("hello-stderr"));
            assert!(!ok_res.summary.contains('\n'));
            assert!(ok_res.summary.contains("passed"));

            let fail_check = sample_check("fail", fail_command, "* * * * *", true);
            let fail_res = run_maintenance_check(dir.path(), &fail_check, 10);
            assert!(!fail_res.passed);
            assert_eq!(fail_res.exit_code, Some(7));
            assert_eq!(fail_res.ran_at_ms, fixed_ms);
            assert!(fail_res.summary.contains("exit 7"));
            assert!(fail_res.summary.contains("bad news"));
            assert!(!fail_res.summary.contains('\n'));
        });
    }

    #[test]
    fn run_maintenance_check_enforces_timeout() {
        let dir = TempDir::new("timeout");
        let slow_command = if cfg!(windows) {
            "ping -n 11 127.0.0.1 > nul"
        } else {
            "sleep 10"
        };
        let slow_check = sample_check("slow", slow_command, "* * * * *", true);
        let res = run_maintenance_check(dir.path(), &slow_check, 1);
        assert!(!res.passed);
        assert_eq!(res.exit_code, None);
        assert!(res.summary.contains("timed out"));
    }

    #[test]
    fn truncate_tail_utf8_preserves_utf8_boundaries() {
        // Verify UTF-8 boundary truncation with 4-byte emoji characters.
        let payload = "🚀".repeat(1500); // 6000 bytes
        let tail = truncate_tail_utf8(&payload, MAX_OUTPUT_TAIL_BYTES);
        assert!(tail.len() <= MAX_OUTPUT_TAIL_BYTES);
        assert_eq!(tail.len() % 4, 0);
        assert!(tail.chars().all(|c| c == '🚀'));
    }
}
