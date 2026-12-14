//! Context Guardian P0: protect working context across compaction boundaries.
//!
//! Long-running agent sessions are periodically compacted. Compaction is lossy:
//! open todos, recorded decisions, referenced file paths, and active constraints
//! can disappear from the transcript even though they are still actionable. This
//! module captures that state *before* compaction and audits the result *after*
//! it:
//!
//! 1. [`capture_pre_compaction`] builds a [`PreCompactionSnapshot`] from the
//!    session todos and the live transcript lines.
//! 2. [`audit_compaction`] checks, case-insensitively, which captured items
//!    survived into the compacted text.
//! 3. [`append_missing_items`] restores every missing item under a
//!    `## Context Guardian — Recovered Items` section so nothing is silently
//!    lost.
//!
//! All functions are pure and deterministic; the snapshot and audit are
//! serializable so callers can persist them alongside a run record.

use serde::{Deserialize, Serialize};

use crate::store::{TodoItem, TodoStatus};

/// Marker heading used by [`append_missing_items`] when items were lost.
pub const RECOVERY_HEADER: &str = "## Context Guardian — Recovered Items";

/// Items worth preserving that were present before a context compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreCompactionSnapshot {
    /// Todos that are still pending or in progress.
    pub open_todos: Vec<String>,
    /// Transcript lines that record a decision (e.g. "decision", "karar").
    pub decisions: Vec<String>,
    /// Repository paths mentioned in the transcript (e.g. `crates/...`).
    pub file_refs: Vec<String>,
    /// Transcript lines that impose a constraint (e.g. "must", "never").
    pub active_constraints: Vec<String>,
}

impl PreCompactionSnapshot {
    /// Total number of individual items captured across every category.
    pub fn total_items(&self) -> usize {
        self.open_todos.len()
            + self.decisions.len()
            + self.file_refs.len()
            + self.active_constraints.len()
    }

    /// Number of items that [`audit_compaction`] can verify.
    ///
    /// Constraints are captured for recovery context but are intentionally not
    /// audited: a compacted summary may restate them with different wording, so
    /// substring matching would produce false positives.
    pub fn audited_items(&self) -> usize {
        self.open_todos.len() + self.decisions.len() + self.file_refs.len()
    }

    /// Returns true when nothing actionable was captured.
    pub fn is_empty(&self) -> bool {
        self.total_items() == 0
    }
}

/// Result of checking a compacted transcript against a pre-compaction snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionAudit {
    /// Number of audited captured items still present in the compacted text.
    pub preserved_count: usize,
    /// Open todos that disappeared during compaction.
    pub missing_todos: Vec<String>,
    /// Decisions that disappeared during compaction.
    pub missing_decisions: Vec<String>,
    /// File references that disappeared during compaction.
    pub missing_files: Vec<String>,
    /// True when nothing auditable from the snapshot was lost.
    pub passed: bool,
}

impl CompactionAudit {
    /// Total number of items reported as missing.
    pub fn missing_count(&self) -> usize {
        self.missing_todos.len() + self.missing_decisions.len() + self.missing_files.len()
    }
}

/// Keyword fragments that mark a transcript line as a decision record.
const DECISION_KEYWORDS: &[&str] = &["decision", "karar", "decided", "chosen"];

/// Keyword fragments that mark a transcript line as an active constraint.
const CONSTRAINT_KEYWORDS: &[&str] = &["must", "never", "do not", "zorunlu"];

/// Path prefixes that identify repository file references.
const FILE_PATH_PREFIXES: &[&str] = &["crates/", "src/", "docs/"];

/// Captures the actionable state of a session before compaction runs.
///
/// Only pending and in-progress todos are kept: completed work is not at risk,
/// and cancelled work is intentionally out of scope. Transcript lines are
/// classified independently per category, so a line that both records a
/// decision and states a constraint lands in both lists.
pub fn capture_pre_compaction(
    todos: &[TodoItem],
    transcript_lines: &[String],
) -> PreCompactionSnapshot {
    let mut snapshot = PreCompactionSnapshot {
        open_todos: Vec::new(),
        decisions: Vec::new(),
        file_refs: Vec::new(),
        active_constraints: Vec::new(),
    };

    for todo in todos {
        if matches!(todo.status, TodoStatus::Pending | TodoStatus::InProgress) {
            push_unique(&mut snapshot.open_todos, todo.content.trim());
        }
    }

    for line in transcript_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let lower = trimmed.to_lowercase();
        if DECISION_KEYWORDS
            .iter()
            .any(|keyword| lower.contains(keyword))
        {
            push_unique(&mut snapshot.decisions, trimmed);
        }
        if CONSTRAINT_KEYWORDS
            .iter()
            .any(|keyword| lower.contains(keyword))
        {
            push_unique(&mut snapshot.active_constraints, trimmed);
        }

        for raw_token in trimmed.split_whitespace() {
            if let Some(path) = normalize_file_path(raw_token) {
                push_unique(&mut snapshot.file_refs, &path);
            }
        }
    }

    snapshot
}

/// Audits a compacted transcript against the pre-compaction snapshot.
///
/// Matching is case-insensitive and substring based: an item counts as
/// preserved when its normalized text appears anywhere in `compacted_text`.
/// An empty snapshot always passes.
pub fn audit_compaction(snapshot: &PreCompactionSnapshot, compacted_text: &str) -> CompactionAudit {
    let haystack = compacted_text.to_lowercase();

    let missing_todos = missing_items(&snapshot.open_todos, &haystack);
    let missing_decisions = missing_items(&snapshot.decisions, &haystack);
    let missing_files = missing_items(&snapshot.file_refs, &haystack);

    let missing_count = missing_todos.len() + missing_decisions.len() + missing_files.len();
    let preserved_count = snapshot.audited_items().saturating_sub(missing_count);

    CompactionAudit {
        preserved_count,
        missing_todos,
        missing_decisions,
        missing_files,
        passed: missing_count == 0,
    }
}

/// Appends a recovery section when compaction lost snapshot items.
///
/// A passing audit returns the text unchanged. A failed audit appends (or
/// refreshes) the [`RECOVERY_HEADER`] section with one concise bullet per
/// missing item. Re-running the function is idempotent: an existing recovery
/// section is replaced instead of duplicated.
pub fn append_missing_items(compacted_text: &str, audit: &CompactionAudit) -> String {
    if audit.passed || audit.missing_count() == 0 {
        return compacted_text.to_owned();
    }

    let mut base = compacted_text.trim_end().to_owned();
    if let Some(position) = base.find(RECOVERY_HEADER) {
        base.truncate(position);
        base = base.trim_end().to_owned();
    }

    let mut section = String::new();
    section.push_str(RECOVERY_HEADER);
    section.push_str(
        "\n\nThe compacted context dropped items captured before compaction. Restore them:\n",
    );

    for todo in &audit.missing_todos {
        section.push_str(&format!("\n- todo: {todo}"));
    }
    for decision in &audit.missing_decisions {
        section.push_str(&format!("\n- decision: {decision}"));
    }
    for file in &audit.missing_files {
        section.push_str(&format!("\n- file: {file}"));
    }
    section.push('\n');

    if base.is_empty() {
        section
    } else {
        format!("{base}\n\n{section}")
    }
}

/// Returns the snapshot items whose normalized text is absent from the haystack.
fn missing_items(items: &[String], haystack: &str) -> Vec<String> {
    items
        .iter()
        .filter(|item| !haystack.contains(&item.to_lowercase()))
        .cloned()
        .collect()
}

/// Extracts a repository path from a raw transcript token, if one is present.
///
/// Handles punctuation wrapping (`` `src/main.rs` ``, `(docs/adr.md)`) and
/// `path:line` suffixes while leaving ordinary prose untouched.
fn normalize_file_path(token: &str) -> Option<String> {
    let trimmed = token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '\''
                | '"'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ','
                | ';'
                | ':'
                | '.'
                | '!'
                | '?'
        )
    });
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if trimmed.is_empty() {
        return None;
    }

    let candidate = match trimmed.split_once(':') {
        Some((path_part, suffix))
            if suffix
                .chars()
                .all(|c| c.is_ascii_digit() || c == ':' || c == ' ') =>
        {
            path_part
        }
        _ => trimmed,
    };

    FILE_PATH_PREFIXES.iter().find_map(|prefix| {
        let rest = candidate.strip_prefix(prefix)?;
        let rest = rest.trim_matches('/');
        if rest.is_empty() {
            None
        } else {
            Some(format!("{prefix}{rest}"))
        }
    })
}

/// Pushes a trimmed, non-empty, not-yet-present value into a list.
fn push_unique(list: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || list.iter().any(|existing| existing == value) {
        return;
    }
    list.push(value.to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(id: &str, content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: id.to_owned(),
            content: content.to_owned(),
            status,
        }
    }

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn sample_snapshot() -> PreCompactionSnapshot {
        PreCompactionSnapshot {
            open_todos: vec!["Wire the audit into engine".to_owned()],
            decisions: vec!["Decision: keep the audit pure".to_owned()],
            file_refs: vec!["crates/dingo-core/src/engine.rs".to_owned()],
            active_constraints: vec!["Never rewrite user todos".to_owned()],
        }
    }

    #[test]
    fn capture_keeps_only_open_todos() {
        let todos = vec![
            todo("1", "Ship the schema", TodoStatus::Completed),
            todo("2", "Write the audit", TodoStatus::Pending),
            todo("3", "Wire the engine", TodoStatus::InProgress),
            todo("4", "Dropped scope", TodoStatus::Cancelled),
        ];

        let snapshot = capture_pre_compaction(&todos, &[]);

        assert_eq!(
            snapshot.open_todos,
            vec!["Write the audit", "Wire the engine"]
        );
        assert!(snapshot.decisions.is_empty());
        assert!(snapshot.file_refs.is_empty());
        assert!(snapshot.active_constraints.is_empty());
    }

    #[test]
    fn capture_extracts_decisions_files_and_constraints() {
        let todos = vec![todo("1", "Keep this", TodoStatus::Pending)];
        let transcript = lines(&[
            "You: Decision: use SQLite for the audit log",
            "Assistant: Karar: compaction never drops constraints",
            "Assistant: we decided on a pure audit function",
            "Assistant: This must stay deterministic",
            "Assistant: zorunlu: tek dosya düzenlenir",
            "Assistant: touched `crates/dingo-core/src/store.rs` and (docs/adr/0001.md).",
            "Assistant: see src/main.rs:42 for wiring",
            "Assistant: no file paths here",
        ]);

        let snapshot = capture_pre_compaction(&todos, &transcript);

        assert_eq!(snapshot.open_todos, vec!["Keep this"]);
        assert_eq!(snapshot.decisions.len(), 3);
        assert!(snapshot.decisions[0].starts_with("You: Decision:"));
        assert!(snapshot.decisions[1].contains("Karar:"));
        assert!(snapshot.decisions[2].contains("decided"));
        assert_eq!(
            snapshot.file_refs,
            vec![
                "crates/dingo-core/src/store.rs",
                "docs/adr/0001.md",
                "src/main.rs",
            ]
        );
        assert_eq!(
            snapshot.active_constraints,
            vec![
                "Assistant: Karar: compaction never drops constraints",
                "Assistant: This must stay deterministic",
                "Assistant: zorunlu: tek dosya düzenlenir",
            ]
        );
    }

    #[test]
    fn capture_deduplicates_repeated_items() {
        let todos = vec![
            todo("1", "Same todo", TodoStatus::Pending),
            todo("2", "Same todo", TodoStatus::InProgress),
        ];
        let transcript = lines(&[
            "Decision: keep it simple",
            "Decision: keep it simple",
            "Edit crates/dingo-core/src/lib.rs and crates/dingo-core/src/lib.rs",
        ]);

        let snapshot = capture_pre_compaction(&todos, &transcript);

        assert_eq!(snapshot.open_todos, vec!["Same todo"]);
        assert_eq!(snapshot.decisions, vec!["Decision: keep it simple"]);
        assert_eq!(snapshot.file_refs, vec!["crates/dingo-core/src/lib.rs"]);
    }

    #[test]
    fn audit_passes_when_everything_survives() {
        let snapshot = sample_snapshot();
        let compacted = "## Summary\n\n\
            - Wire the audit into engine is still open\n\
            - Decision: keep the audit pure\n\
            - touched crates/dingo-core/src/engine.rs\n\
            - NEVER rewrite user todos\n";

        let audit = audit_compaction(&snapshot, compacted);

        assert!(audit.passed);
        assert_eq!(audit.preserved_count, 3);
        assert!(audit.missing_todos.is_empty());
        assert!(audit.missing_decisions.is_empty());
        assert!(audit.missing_files.is_empty());
        assert_eq!(audit.missing_count(), 0);
    }

    #[test]
    fn audit_detects_missing_items_case_insensitively() {
        let snapshot = sample_snapshot();
        let compacted = "## Summary\n\n- Decision: keep the audit pure\n";

        let audit = audit_compaction(&snapshot, compacted);

        assert!(!audit.passed);
        assert_eq!(audit.preserved_count, 1);
        assert_eq!(audit.missing_todos, vec!["Wire the audit into engine"]);
        assert!(audit.missing_decisions.is_empty());
        assert_eq!(audit.missing_files, vec!["crates/dingo-core/src/engine.rs"]);
    }

    #[test]
    fn audit_passes_for_empty_snapshot() {
        let snapshot = capture_pre_compaction(&[], &[]);
        let audit = audit_compaction(&snapshot, "anything at all");

        assert!(snapshot.is_empty());
        assert!(audit.passed);
        assert_eq!(audit.preserved_count, 0);
        assert_eq!(audit.missing_count(), 0);
    }

    #[test]
    fn append_returns_text_unchanged_when_audit_passes() {
        let snapshot = sample_snapshot();
        let compacted = "Wire the audit into engine. Decision: keep the audit pure. \
            Edit crates/dingo-core/src/engine.rs.";
        let audit = audit_compaction(&snapshot, compacted);

        assert!(audit.passed);
        assert_eq!(append_missing_items(compacted, &audit), compacted);
    }

    #[test]
    fn append_adds_recovery_section_with_missing_items() {
        let snapshot = sample_snapshot();
        let compacted = "## Summary\n\n- Decision: keep the audit pure\n";
        let audit = audit_compaction(&snapshot, compacted);

        let recovered = append_missing_items(compacted, &audit);

        assert!(recovered.starts_with("## Summary"));
        assert!(recovered.contains(RECOVERY_HEADER));
        assert!(recovered.contains("- todo: Wire the audit into engine"));
        assert!(recovered.contains("- file: crates/dingo-core/src/engine.rs"));
        assert!(!recovered.contains("- decision:"));
    }

    #[test]
    fn append_is_idempotent() {
        let snapshot = sample_snapshot();
        let compacted = "## Summary\n\n- Decision: keep the audit pure\n";
        let audit = audit_compaction(&snapshot, compacted);

        let once = append_missing_items(compacted, &audit);
        let twice = append_missing_items(&once, &audit);

        assert_eq!(once, twice);
        assert_eq!(twice.matches(RECOVERY_HEADER).count(), 1);
    }

    #[test]
    fn append_handles_empty_compacted_text() {
        let snapshot = sample_snapshot();
        let audit = audit_compaction(&snapshot, "");

        let recovered = append_missing_items("", &audit);

        assert!(recovered.starts_with(RECOVERY_HEADER));
        assert!(recovered.contains("Wire the audit into engine"));
    }

    #[test]
    fn normalize_file_path_handles_wrapping_and_line_suffixes() {
        assert_eq!(
            normalize_file_path("`src/main.rs`"),
            Some("src/main.rs".to_owned())
        );
        assert_eq!(
            normalize_file_path("(docs/adr.md)."),
            Some("docs/adr.md".to_owned())
        );
        assert_eq!(
            normalize_file_path("crates/dingo-core/src/store.rs:322"),
            Some("crates/dingo-core/src/store.rs".to_owned())
        );
        assert_eq!(normalize_file_path("docs/"), None);
        assert_eq!(normalize_file_path("decision:"), None);
        assert_eq!(normalize_file_path("some/other/path.rs"), None);
    }
}
