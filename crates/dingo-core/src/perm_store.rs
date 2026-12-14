//! Persistent project-scoped permission rules ("approve and remember") and unattended-mode
//! enforcement.
//!
//! Rules live in `<data_dir>/permission-rules.json` and are evaluated per tool action. They
//! complement [`crate::permissions::PermissionPolicy`], which is project-local and read-only:
//! this store accumulates decisions made interactively while a run is in progress.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::permissions::PermissionDecision;

/// File name used inside the data directory for persisted rules.
pub const RULES_FILE_NAME: &str = "permission-rules.json";

/// Project selector that matches every project.
pub const GLOBAL_PROJECT: &str = "*";

/// Effect a matching persistent rule applies to a tool action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Deny,
    Ask,
}

impl RuleEffect {
    /// Evaluator precedence: `Deny` beats `Allow` beats `Ask`.
    const fn priority(self) -> u8 {
        match self {
            Self::Deny => 0,
            Self::Allow => 1,
            Self::Ask => 2,
        }
    }
}

/// One remembered decision scoped to a project, action, and resource glob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentRule {
    pub id: String,
    pub project_root: String,
    pub action: String,
    pub resource_glob: String,
    pub effect: RuleEffect,
    #[serde(default)]
    pub note: Option<String>,
    pub created_at_ms: i64,
}

/// Result of evaluating remembered rules against one tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMatch {
    pub effect: RuleEffect,
    pub rule_id: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// Matches `value` against a glob `pattern` supporting `*`, `?`, and `**`.
///
/// Semantics:
/// - `**` matches any sequence of characters, including `/` and the empty sequence.
/// - `*` matches any sequence of characters except `/`, unless the pattern contains no `/`
///   (then it also matches across separators, so `cargo test*` covers a whole command line).
/// - `?` matches exactly one character except `/`.
/// - `pattern` ending in `/**` also matches the bare prefix directory itself.
/// - Matching is case-sensitive and literal otherwise.
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("/**") {
        if value == prefix {
            return true;
        }
    }

    let pattern_chars: Vec<char> = pattern.chars().collect();
    let value_chars: Vec<char> = value.chars().collect();
    let star_crosses_separator = !pattern.contains('/');
    let mut memo = vec![vec![None; value_chars.len() + 1]; pattern_chars.len() + 1];
    glob_match_at(
        &pattern_chars,
        &value_chars,
        0,
        0,
        star_crosses_separator,
        &mut memo,
    )
}

fn glob_match_at(
    pattern: &[char],
    value: &[char],
    pi: usize,
    vi: usize,
    star_crosses_separator: bool,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(cached) = memo[pi][vi] {
        return cached;
    }

    let matched = if pi == pattern.len() {
        vi == value.len()
    } else {
        match pattern[pi] {
            '*' if pattern.get(pi + 1) == Some(&'*') => {
                let after_double = pi + 2;
                if pattern.get(after_double) == Some(&'/') {
                    // `**/` matches zero or more whole path segments.
                    let resume = after_double + 1;
                    let mut matched =
                        glob_match_at(pattern, value, resume, vi, star_crosses_separator, memo);
                    let mut k = vi + 1;
                    while !matched && k <= value.len() {
                        if value[k - 1] == '/' {
                            matched = glob_match_at(
                                pattern,
                                value,
                                resume,
                                k,
                                star_crosses_separator,
                                memo,
                            );
                        }
                        k += 1;
                    }
                    matched
                } else {
                    let mut k = vi;
                    let mut matched = false;
                    while !matched && k <= value.len() {
                        matched = glob_match_at(
                            pattern,
                            value,
                            after_double,
                            k,
                            star_crosses_separator,
                            memo,
                        );
                        k += 1;
                    }
                    matched
                }
            }
            '*' => {
                let mut matched =
                    glob_match_at(pattern, value, pi + 1, vi, star_crosses_separator, memo);
                let mut k = vi + 1;
                while !matched && k <= value.len() {
                    let ch = value[k - 1];
                    if !star_crosses_separator && ch == '/' {
                        break;
                    }
                    matched =
                        glob_match_at(pattern, value, pi + 1, k, star_crosses_separator, memo);
                    k += 1;
                }
                matched
            }
            '?' => {
                vi < value.len()
                    && value[vi] != '/'
                    && glob_match_at(pattern, value, pi + 1, vi + 1, star_crosses_separator, memo)
            }
            literal => {
                vi < value.len()
                    && value[vi] == literal
                    && glob_match_at(pattern, value, pi + 1, vi + 1, star_crosses_separator, memo)
            }
        }
    };

    memo[pi][vi] = Some(matched);
    matched
}

fn rules_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join(RULES_FILE_NAME)
}

/// Loads persisted rules from `<data_dir>/permission-rules.json`.
///
/// A missing file yields an empty list. Malformed JSON is reported as
/// [`io::ErrorKind::InvalidData`] so callers can decide whether to fail closed.
pub fn load_rules(data_dir: &Path) -> io::Result<Vec<PersistentRule>> {
    let path = rules_path(data_dir);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }

    if let Ok(rules) = serde_json::from_str::<Vec<PersistentRule>>(&raw) {
        return Ok(rules);
    }

    #[derive(Deserialize)]
    struct RulesEnvelope {
        rules: Vec<PersistentRule>,
    }

    serde_json::from_str::<RulesEnvelope>(&raw)
        .map(|envelope| envelope.rules)
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "failed to parse permission rules at {}: {err}",
                    path.display()
                ),
            )
        })
}

/// Persists `rules` to `<data_dir>/permission-rules.json` atomically with `0600` mode on unix.
pub fn save_rules(data_dir: &Path, rules: &[PersistentRule]) -> io::Result<()> {
    let json = serde_json::to_string_pretty(rules).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize permission rules: {err}"),
        )
    })?;
    write_atomic(&rules_path(data_dir), &json)
}

/// Remembers a decision, updating the existing rule for the same
/// `(project_root, action, resource_glob)` triple instead of appending a duplicate.
///
/// `created_at_ms` is refreshed on update because the persisted timestamp describes when the
/// currently effective rule content was last confirmed.
pub fn approve_and_remember(
    data_dir: &Path,
    project_root: &str,
    action: &str,
    resource_glob: &str,
    effect: RuleEffect,
    note: Option<String>,
    now_ms: i64,
) -> io::Result<PersistentRule> {
    let mut rules = load_rules(data_dir)?;

    if let Some(existing) = rules.iter_mut().find(|rule| {
        rule.project_root == project_root
            && rule.action == action
            && rule.resource_glob == resource_glob
    }) {
        existing.effect = effect;
        existing.note = note;
        existing.created_at_ms = now_ms;
        let updated = existing.clone();
        save_rules(data_dir, &rules)?;
        return Ok(updated);
    }

    let rule = PersistentRule {
        id: uuid::Uuid::new_v4().to_string(),
        project_root: project_root.to_owned(),
        action: action.to_owned(),
        resource_glob: resource_glob.to_owned(),
        effect,
        note,
        created_at_ms: now_ms,
    };
    rules.push(rule.clone());
    save_rules(data_dir, &rules)?;
    Ok(rule)
}

/// Removes the rule with `rule_id`. Returns `true` when a rule was removed.
pub fn revoke_rule(data_dir: &Path, rule_id: &str) -> io::Result<bool> {
    let rules = load_rules(data_dir)?;
    let before = rules.len();
    let remaining: Vec<PersistentRule> = rules
        .into_iter()
        .filter(|rule| rule.id != rule_id)
        .collect();

    if remaining.len() == before {
        return Ok(false);
    }
    save_rules(data_dir, &remaining)?;
    Ok(true)
}

/// Evaluates `rules` for one tool invocation.
///
/// Matching requires the rule project to equal `project_root` or [`GLOBAL_PROJECT`], the rule
/// action to equal `action` (or be `*`/a matching glob), and the rule resource glob to match
/// `resource`. Precedence is `Deny` > `Allow` > `Ask`; ties keep list order.
pub fn evaluate_remembered_rules(
    rules: &[PersistentRule],
    project_root: &str,
    action: &str,
    resource: &str,
) -> Option<RuleMatch> {
    let mut best: Option<&PersistentRule> = None;

    for rule in rules {
        if !project_matches(&rule.project_root, project_root) {
            continue;
        }
        if !action_matches(&rule.action, action) {
            continue;
        }
        if !glob_matches(&rule.resource_glob, resource) {
            continue;
        }
        let is_better = match best {
            Some(current) => rule.effect.priority() < current.effect.priority(),
            None => true,
        };
        if is_better {
            best = Some(rule);
        }
    }

    best.map(|rule| RuleMatch {
        effect: rule.effect,
        rule_id: rule.id.clone(),
        note: rule.note.clone(),
    })
}

fn project_matches(rule_project: &str, project_root: &str) -> bool {
    rule_project == GLOBAL_PROJECT || rule_project == project_root
}

fn action_matches(rule_action: &str, action: &str) -> bool {
    rule_action == action || rule_action == GLOBAL_PROJECT || glob_matches(rule_action, action)
}

/// Converts `Ask` decisions into `Deny` inside unattended runs; other decisions pass through.
pub fn enforce_unattended(decision: PermissionDecision, unattended: bool) -> PermissionDecision {
    match (unattended, decision) {
        (true, PermissionDecision::Ask(reason)) => {
            PermissionDecision::Deny(format!("unattended mode: {reason}"))
        }
        (_, other) => other,
    }
}

/// Writes `contents` to `path` via a sibling temp file, `sync_all`, and `rename`.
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
        .and_then(|name| name.to_str())
        .unwrap_or("permission-rules");
    let temp = parent.join(format!(".{file_name}.tmp-{}", uuid::Uuid::new_v4()));

    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut handle = opts.open(&temp)?;
        handle.write_all(contents.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("dingo-perm-store-{label}-{}", uuid::Uuid::new_v4()));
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

    fn rule(
        id: &str,
        project_root: &str,
        action: &str,
        resource_glob: &str,
        effect: RuleEffect,
    ) -> PersistentRule {
        PersistentRule {
            id: id.to_owned(),
            project_root: project_root.to_owned(),
            action: action.to_owned(),
            resource_glob: resource_glob.to_owned(),
            effect,
            note: None,
            created_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn glob_matches_exact_and_literal() {
        assert!(glob_matches("cargo test", "cargo test"));
        assert!(!glob_matches("cargo test", "cargo test --lib"));
        assert!(glob_matches(
            "/Users/dev/proj/main.rs",
            "/Users/dev/proj/main.rs"
        ));
        assert!(!glob_matches("/Users/dev/proj", "/Users/dev/proj/"));
        assert!(glob_matches("", ""));
        assert!(!glob_matches("", "x"));
        assert!(glob_matches("a+b", "a+b"));
        assert!(!glob_matches("a+b", "aab"));
    }

    #[test]
    fn glob_matches_star() {
        assert!(glob_matches("cargo test*", "cargo test"));
        assert!(glob_matches(
            "cargo test*",
            "cargo test --lib --all-features"
        ));
        assert!(glob_matches("*", "anything at all"));
        assert!(glob_matches("*.rs", "src/lib.rs"));
        assert!(!glob_matches("*.rs", "src/lib.toml"));
        // Patterns containing `/` keep `*` inside a single path segment.
        assert!(glob_matches("src/*.rs", "src/lib.rs"));
        assert!(!glob_matches("src/*.rs", "src/nested/lib.rs"));
    }

    #[test]
    fn glob_matches_question_mark() {
        assert!(glob_matches("file?.txt", "file1.txt"));
        assert!(!glob_matches("file?.txt", "file.txt"));
        assert!(!glob_matches("file?.txt", "file12.txt"));
        assert!(glob_matches("?.rs", "a.rs"));
        assert!(!glob_matches("?.rs", "ab.rs"));
    }

    #[test]
    fn glob_matches_double_star() {
        assert!(glob_matches(
            "/Users/dev/proj/**",
            "/Users/dev/proj/src/main.rs"
        ));
        assert!(glob_matches(
            "/Users/dev/proj/**",
            "/Users/dev/proj/a/b/c.txt"
        ));
        assert!(glob_matches("/Users/dev/proj/**", "/Users/dev/proj"));
        assert!(!glob_matches(
            "/Users/dev/proj/**",
            "/Users/dev/other/main.rs"
        ));
        assert!(glob_matches("**", "a/b/c"));
        assert!(glob_matches("**/*.rs", "a/b/lib.rs"));
        assert!(glob_matches("src/**/mod.rs", "src/a/b/mod.rs"));
        assert!(glob_matches("src/**/mod.rs", "src/mod.rs"));
        assert!(!glob_matches("src/**/mod.rs", "tests/mod.rs"));
    }

    #[test]
    fn approve_and_remember_persists_new_rule() {
        let dir = TempDir::new("create");

        let created = approve_and_remember(
            dir.path(),
            "/Users/dev/proj",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
            Some("test suite approved".to_owned()),
            1_700_000_000_000,
        )
        .expect("approve");

        assert!(!created.id.is_empty());
        assert_eq!(created.action, "bash");
        assert_eq!(created.effect, RuleEffect::Allow);
        assert_eq!(created.created_at_ms, 1_700_000_000_000);

        let loaded = load_rules(dir.path()).expect("load");
        assert_eq!(loaded, vec![created]);
    }

    #[test]
    fn approve_and_remember_deduplicates_triple() {
        let dir = TempDir::new("dedup");

        let first = approve_and_remember(
            dir.path(),
            "/Users/dev/proj",
            "bash",
            "cargo test*",
            RuleEffect::Ask,
            None,
            1_000,
        )
        .expect("first");

        let second = approve_and_remember(
            dir.path(),
            "/Users/dev/proj",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
            Some("approved for the run".to_owned()),
            2_000,
        )
        .expect("second");

        assert_eq!(first.id, second.id, "dedup keeps the original rule id");
        assert_eq!(second.effect, RuleEffect::Allow);
        assert_eq!(second.note.as_deref(), Some("approved for the run"));
        assert_eq!(second.created_at_ms, 2_000);

        let loaded = load_rules(dir.path()).expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], second);

        // A different project, action, or glob is a separate rule.
        approve_and_remember(
            dir.path(),
            "/Users/dev/other",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
            None,
            3_000,
        )
        .expect("other project");
        assert_eq!(load_rules(dir.path()).expect("load").len(), 2);
    }

    #[test]
    fn deny_beats_allow_and_ask() {
        let rules = vec![
            rule("ask", "/proj", "bash", "rm -rf *", RuleEffect::Ask),
            rule("allow", "/proj", "bash", "rm -rf build*", RuleEffect::Allow),
            rule("deny", "/proj", "bash", "rm -rf *", RuleEffect::Deny),
        ];

        let matched =
            evaluate_remembered_rules(&rules, "/proj", "bash", "rm -rf target").expect("matched");
        assert_eq!(matched.effect, RuleEffect::Deny);
        assert_eq!(matched.rule_id, "deny");
    }

    #[test]
    fn allow_beats_ask() {
        let rules = vec![
            rule("ask", "/proj", "bash", "git push*", RuleEffect::Ask),
            rule("allow", "/proj", "bash", "git push*", RuleEffect::Allow),
        ];

        let matched = evaluate_remembered_rules(&rules, "/proj", "bash", "git push origin main")
            .expect("matched");
        assert_eq!(matched.effect, RuleEffect::Allow);
        assert_eq!(matched.rule_id, "allow");
    }

    #[test]
    fn ask_returned_when_only_ask_matches() {
        let rules = vec![rule("ask", "/proj", "bash", "git push*", RuleEffect::Ask)];
        let matched =
            evaluate_remembered_rules(&rules, "/proj", "bash", "git push").expect("matched");
        assert_eq!(matched.effect, RuleEffect::Ask);
    }

    #[test]
    fn no_match_returns_none() {
        let rules = vec![rule(
            "allow",
            "/proj",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
        )];
        assert_eq!(
            evaluate_remembered_rules(&rules, "/proj", "bash", "cargo build"),
            None
        );
        assert_eq!(
            evaluate_remembered_rules(&rules, "/proj", "write", "cargo test"),
            None
        );
    }

    #[test]
    fn rules_are_project_isolated() {
        let rules = vec![rule(
            "proj-a",
            "/Users/dev/a",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
        )];

        assert!(evaluate_remembered_rules(&rules, "/Users/dev/a", "bash", "cargo test").is_some());
        assert_eq!(
            evaluate_remembered_rules(&rules, "/Users/dev/b", "bash", "cargo test"),
            None
        );
        // A sibling path sharing a prefix is not the same project.
        assert_eq!(
            evaluate_remembered_rules(&rules, "/Users/dev/ab", "bash", "cargo test"),
            None
        );
    }

    #[test]
    fn global_rules_apply_to_every_project() {
        let rules = vec![rule(
            "global",
            GLOBAL_PROJECT,
            "bash",
            "cargo fmt*",
            RuleEffect::Allow,
        )];

        let matched = evaluate_remembered_rules(&rules, "/anywhere/else", "bash", "cargo fmt")
            .expect("global match");
        assert_eq!(matched.rule_id, "global");
    }

    #[test]
    fn global_deny_still_beats_project_allow() {
        let rules = vec![
            rule("project-allow", "/proj", "bash", "rm *", RuleEffect::Allow),
            rule(
                "global-deny",
                GLOBAL_PROJECT,
                "bash",
                "rm *",
                RuleEffect::Deny,
            ),
        ];

        let matched =
            evaluate_remembered_rules(&rules, "/proj", "bash", "rm notes.txt").expect("match");
        assert_eq!(matched.effect, RuleEffect::Deny);
        assert_eq!(matched.rule_id, "global-deny");
    }

    #[test]
    fn action_wildcard_matches_all_actions() {
        let rules = vec![rule("any", "/proj", "*", "src/**", RuleEffect::Ask)];
        assert!(evaluate_remembered_rules(&rules, "/proj", "write", "src/main.rs").is_some());
        assert!(evaluate_remembered_rules(&rules, "/proj", "edit", "src/main.rs").is_some());
        assert!(evaluate_remembered_rules(&rules, "/proj", "write", "tests/main.rs").is_none());
    }

    #[test]
    fn revoke_rule_removes_once() {
        let dir = TempDir::new("revoke");

        let first = approve_and_remember(
            dir.path(),
            "/proj",
            "bash",
            "cargo test*",
            RuleEffect::Allow,
            None,
            1_000,
        )
        .expect("first");
        let second = approve_and_remember(
            dir.path(),
            "/proj",
            "bash",
            "cargo build*",
            RuleEffect::Allow,
            None,
            1_000,
        )
        .expect("second");

        assert!(revoke_rule(dir.path(), &first.id).expect("revoke"));
        let remaining = load_rules(dir.path()).expect("load");
        assert_eq!(remaining, vec![second]);

        // Second revoke of the same id is a no-op.
        assert!(!revoke_rule(dir.path(), &first.id).expect("revoke again"));
        assert!(!revoke_rule(dir.path(), "missing-id").expect("revoke missing"));
        assert_eq!(load_rules(dir.path()).expect("load").len(), 1);
    }

    #[test]
    fn revoke_rule_on_missing_file_is_false() {
        let dir = TempDir::new("revoke-missing");
        assert!(!revoke_rule(dir.path(), "anything").expect("revoke"));
        assert!(!rules_path(dir.path()).exists());
    }

    #[test]
    fn enforce_unattended_converts_ask_to_deny() {
        match enforce_unattended(PermissionDecision::Ask("bash: git push".to_owned()), true) {
            PermissionDecision::Deny(reason) => {
                assert_eq!(reason, "unattended mode: bash: git push");
            }
            other => panic!("expected deny, got {other:?}"),
        }

        assert_eq!(
            enforce_unattended(PermissionDecision::Allow, true),
            PermissionDecision::Allow
        );
        assert_eq!(
            enforce_unattended(PermissionDecision::Deny("blocked".to_owned()), true),
            PermissionDecision::Deny("blocked".to_owned())
        );
        assert_eq!(
            enforce_unattended(PermissionDecision::Ask("why".to_owned()), false),
            PermissionDecision::Ask("why".to_owned())
        );
    }

    #[test]
    fn persistence_round_trip_preserves_every_field() {
        let dir = TempDir::new("round-trip");

        let rules = vec![
            PersistentRule {
                id: "rule-1".to_owned(),
                project_root: "/Users/dev/proj".to_owned(),
                action: "bash".to_owned(),
                resource_glob: "cargo test*".to_owned(),
                effect: RuleEffect::Allow,
                note: Some("tests are safe".to_owned()),
                created_at_ms: 1_700_000_000_123,
            },
            PersistentRule {
                id: "rule-2".to_owned(),
                project_root: GLOBAL_PROJECT.to_owned(),
                action: "write".to_owned(),
                resource_glob: "/Users/dev/proj/**".to_owned(),
                effect: RuleEffect::Deny,
                note: None,
                created_at_ms: 1_700_000_000_456,
            },
            PersistentRule {
                id: "rule-3".to_owned(),
                project_root: "/Users/dev/proj".to_owned(),
                action: "mcp_call_tool".to_owned(),
                resource_glob: "*".to_owned(),
                effect: RuleEffect::Ask,
                note: Some("review each call".to_owned()),
                created_at_ms: 1_700_000_000_789,
            },
        ];

        save_rules(dir.path(), &rules).expect("save");
        assert_eq!(load_rules(dir.path()).expect("load"), rules);

        // Effects serialize as snake_case at rest.
        let raw = fs::read_to_string(rules_path(dir.path())).expect("read");
        assert!(raw.contains("\"allow\""));
        assert!(raw.contains("\"deny\""));
        assert!(raw.contains("\"ask\""));
    }

    #[test]
    fn load_missing_file_returns_empty() {
        let dir = TempDir::new("missing");
        assert!(load_rules(dir.path()).expect("load").is_empty());
    }

    #[test]
    fn load_accepts_wrapped_envelope() {
        let dir = TempDir::new("envelope");
        let wrapped = format!(
            "{{\"rules\":[{}]}}",
            serde_json::to_string(&rule("r", "/proj", "bash", "ls*", RuleEffect::Allow)).unwrap()
        );
        fs::write(rules_path(dir.path()), wrapped).expect("write");

        let loaded = load_rules(dir.path()).expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "r");
    }

    #[test]
    fn load_rejects_malformed_json() {
        let dir = TempDir::new("malformed");
        fs::write(rules_path(dir.path()), "{not json").expect("write");
        let err = load_rules(dir.path()).expect_err("must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn save_creates_missing_data_dir() {
        let dir = TempDir::new("nested");
        let data_dir = dir.path().join("nested").join("data");
        save_rules(&data_dir, &[]).expect("save");
        assert!(rules_path(&data_dir).exists());
        assert!(load_rules(&data_dir).expect("load").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("perms");
        save_rules(dir.path(), &[]).expect("save");
        let mode = fs::metadata(rules_path(dir.path()))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_files() {
        let dir = TempDir::new("atomic");
        save_rules(dir.path(), &[]).expect("save");
        save_rules(
            dir.path(),
            &[rule("r", "/proj", "bash", "ls*", RuleEffect::Allow)],
        )
        .expect("save again");

        let names: Vec<String> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![RULES_FILE_NAME.to_owned()]);
    }
}
