//! Deterministic Conventional Commits messages for Dingo worktree commits.
//!
//! The message is derived from the run summary, the raw task prompt, and the changed paths.
//! No model call is made, so the same inputs always produce the same commit message.

/// Inputs used to build a worktree commit message.
pub struct CommitContext<'a> {
    pub task: &'a str,
    pub summary: Option<&'a str>,
    pub changed_paths: &'a [String],
    /// Verification commands that passed before this commit (shown as proof in the body).
    pub verified_commands: &'a [String],
    pub run_id: &'a str,
    pub attempt: u32,
    pub role: &'a str,
    pub provider: &'a str,
}

/// Maximum subject length, leaving room for `type(scope): ` within a 72-char header.
const MAX_SUBJECT_CHARS: usize = 50;
/// Maximum number of changed files listed in the commit body.
const MAX_LISTED_FILES: usize = 6;
/// Maximum number of verification commands shown in the commit body.
const MAX_LISTED_COMMANDS: usize = 3;
/// Maximum number of summary characters appended to the commit body.
const MAX_BODY_SUMMARY_CHARS: usize = 400;
/// Maximum accepted scope length.
const MAX_SCOPE_CHARS: usize = 20;

/// Builds a Conventional Commits message for a run, falling back to the legacy
/// `dingo: run <id> (attempt N)` format when no usable subject text exists.
pub fn build_commit_message(ctx: &CommitContext<'_>) -> String {
    let summary_subject = ctx.summary.and_then(first_meaningful_line);
    let subject_source = summary_subject
        .clone()
        .or_else(|| first_meaningful_line(ctx.task));

    let Some(subject_source) = subject_source else {
        return legacy_message(ctx.run_id, ctx.attempt);
    };

    let docs_only = is_docs_only(ctx.changed_paths);
    let commit_type = commit_type(ctx, &subject_source, docs_only);
    let scope = if docs_only {
        None
    } else {
        scope_for_paths(ctx.changed_paths)
    };

    let prefix = match &scope {
        Some(scope) => format!("{commit_type}({scope}): "),
        None => format!("{commit_type}: "),
    };
    // Keep the whole header within 72 chars: the prefix eats into the subject budget.
    let budget = 72usize
        .saturating_sub(prefix.chars().count())
        .clamp(12, MAX_SUBJECT_CHARS);
    let subject = truncate_subject(&subject_source, budget);
    if subject.is_empty() {
        return legacy_message(ctx.run_id, ctx.attempt);
    }

    let header = format!("{prefix}{subject}");

    let mut body = Vec::new();
    body.push(format!(
        "Run: {} attempt {} ({}/{})",
        ctx.run_id,
        ctx.attempt,
        crate::role_display_name(ctx.role),
        ctx.provider
    ));
    body.push(format!("Files: {} changed", ctx.changed_paths.len()));
    for path in ctx.changed_paths.iter().take(MAX_LISTED_FILES) {
        body.push(format!("- {path}"));
    }
    if ctx.changed_paths.len() > MAX_LISTED_FILES {
        body.push(format!(
            "- +{} more",
            ctx.changed_paths.len() - MAX_LISTED_FILES
        ));
    }
    if !ctx.verified_commands.is_empty() {
        let mut commands: Vec<String> = ctx
            .verified_commands
            .iter()
            .take(MAX_LISTED_COMMANDS)
            .map(|cmd| format!("`{}`", truncate_subject(cmd, 40)))
            .collect();
        if ctx.verified_commands.len() > MAX_LISTED_COMMANDS {
            commands.push(format!(
                "+{} more",
                ctx.verified_commands.len() - MAX_LISTED_COMMANDS
            ));
        }
        body.push(format!(
            "Verified ({}): {}",
            ctx.verified_commands.len(),
            commands.join(", ")
        ));
    }

    if let Some(remaining) = remaining_summary(ctx.summary) {
        body.push(remaining);
    }

    format!("{header}\n\n{}", body.join("\n"))
}

fn legacy_message(run_id: &str, attempt: u32) -> String {
    format!("dingo: run {run_id} (attempt {attempt})")
}

/// Extracts the first meaningful line: markdown prefixes, backticks and bold markers removed,
/// whitespace collapsed.
fn first_meaningful_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let cleaned = clean_line(line);
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    })
}

fn clean_line(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let without_prefix = rest
            .strip_prefix('#')
            .or_else(|| rest.strip_prefix('>'))
            .or_else(|| rest.strip_prefix('-'))
            .or_else(|| rest.strip_prefix('*'))
            .map(str::trim_start);
        if let Some(next) = without_prefix {
            rest = next;
            continue;
        }
        if let Some(next) = strip_numbered_prefix(rest) {
            rest = next;
            continue;
        }
        break;
    }

    let without_markup = rest.replace(['`', '*'], "");
    collapse_whitespace(&without_markup)
}

/// Strips `1. ` / `1) ` style ordered-list prefixes.
fn strip_numbered_prefix(line: &str) -> Option<&str> {
    let digits_end = line
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(idx, _)| idx)?;
    if digits_end == 0 {
        return None;
    }
    let rest = line[digits_end..]
        .strip_prefix('.')
        .or_else(|| line[digits_end..].strip_prefix(')'))?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        return None;
    }
    Some(rest)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_subject(subject: &str, max: usize) -> String {
    let trimmed = subject.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(max).collect();
    let cut = head
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, _)| idx)
        .filter(|idx| *idx > 0);
    match cut {
        Some(idx) => head[..idx].trim_end().to_owned(),
        None => head.trim_end().to_owned(),
    }
}

fn commit_type(ctx: &CommitContext<'_>, subject: &str, docs_only: bool) -> &'static str {
    if docs_only {
        return "docs";
    }
    if !ctx.changed_paths.is_empty() && ctx.changed_paths.iter().all(|path| is_test_path(path)) {
        return "test";
    }

    // Scan the summary when there is one; the raw task prompt is a noisy fallback ("... and run
    // the tests") and only used when the agent produced no summary at all.
    let mut context = subject.to_lowercase();
    match ctx.summary {
        Some(summary) => {
            context.push(' ');
            context.push_str(&summary.to_lowercase());
        }
        None => {
            context.push(' ');
            context.push_str(&ctx.task.to_lowercase());
        }
    }
    let subject_lower = subject.to_lowercase();

    // Check explicit type words in the subject first so a body mention like "no bugs found"
    // does not misclassify a feature/refactor commit as a fix.
    if keywords_in(
        &subject_lower,
        FIX_WORDS,
        &["düzelt", "hata", "regres", "bozuk"],
    ) {
        return "fix";
    }
    if keywords_in(&subject_lower, REFACTOR_WORDS, &["sadele", "temizle"]) {
        return "refactor";
    }
    if keywords_in(&subject_lower, PERF_WORDS, &["hızlandır"]) {
        return "perf";
    }
    if keywords_in(&subject_lower, TEST_WORDS, &[]) {
        return "test";
    }
    if keywords_in(&subject_lower, DOCS_WORDS, &["belge"]) {
        return "docs";
    }
    if keywords_in(&subject_lower, CHORE_WORDS, &["sürüm"]) {
        return "chore";
    }
    if keywords_in(
        &subject_lower,
        FEAT_WORDS,
        &["ekle", "uygula", "destek", "yeni", "özellik"],
    ) {
        return "feat";
    }

    // Fall back to the full summary/task body when the subject itself has no strong type signal.
    if keywords_in_unnegated(&context, FIX_WORDS, &["düzelt", "hata", "regres", "bozuk"]) {
        return "fix";
    }
    if keywords_in(&context, REFACTOR_WORDS, &["sadele", "temizle"]) {
        return "refactor";
    }
    if keywords_in(&context, PERF_WORDS, &["hızlandır"]) {
        return "perf";
    }

    if ctx.changed_paths.is_empty() {
        "chore"
    } else {
        "feat"
    }
}

// Exact English tokens: prefix matching would read "fixtures" as "fix" and "latest" as "test".
const FIX_WORDS: &[&str] = &[
    "fix", "fixes", "fixed", "fixing", "bug", "bugs", "bugfix", "crash", "crashes", "crashed",
];
const REFACTOR_WORDS: &[&str] = &[
    "refactor",
    "refactors",
    "refactored",
    "refactoring",
    "simplify",
    "simplifies",
    "simplified",
    "simplification",
];
const PERF_WORDS: &[&str] = &[
    "perf",
    "performance",
    "optimize",
    "optimizes",
    "optimized",
    "optimizing",
    "optimization",
    "speed",
];
const TEST_WORDS: &[&str] = &[
    "test",
    "tests",
    "testing",
    "tested",
    "testcase",
    "testsuite",
];
const DOCS_WORDS: &[&str] = &[
    "docs",
    "doc",
    "documentation",
    "docstring",
    "document",
    "readme",
];
const CHORE_WORDS: &[&str] = &[
    "chore",
    "chores",
    "bump",
    "bumps",
    "bumped",
    "bumping",
    "deps",
    "dependency",
    "dependencies",
    "release",
    "releases",
    "released",
];
const FEAT_WORDS: &[&str] = &[
    "add",
    "adds",
    "added",
    "adding",
    "implement",
    "implements",
    "implemented",
    "implementing",
    "implementation",
    "introduce",
    "introduces",
    "introduced",
    "support",
    "supports",
    "supported",
    "supporting",
    "new",
    "feature",
    "features",
];

/// True when any token in `haystack` equals an `exact` word or starts with a Turkish root
/// (`düzelt` matches `düzeltme`, `ekle` matches `eklendi`).
fn keywords_in(haystack: &str, exact: &[&str], roots: &[&str]) -> bool {
    haystack
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .any(|token| exact.contains(&token) || roots.iter().any(|root| token.starts_with(root)))
}

/// Like [`keywords_in`], but ignores matches immediately preceded by a negation token
/// (`"no bugs"`, `"zero crashes"`, `"without error"`).
fn keywords_in_unnegated(haystack: &str, exact: &[&str], roots: &[&str]) -> bool {
    const NEGATIONS: &[&str] = &["no", "not", "without", "zero", "none", "yok"];
    let tokens: Vec<&str> = haystack
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().enumerate().any(|(idx, token)| {
        let matched = exact.contains(token) || roots.iter().any(|root| token.starts_with(root));
        if !matched {
            return false;
        }
        let prev_negated = idx
            .checked_sub(1)
            .and_then(|i| tokens.get(i))
            .is_some_and(|prev| NEGATIONS.contains(prev));
        !prev_negated
    })
}

fn is_docs_path(path: &str) -> bool {
    path.starts_with("docs/")
        || path.ends_with(".md")
        || path.ends_with(".mdx")
        || path.ends_with(".rst")
        || path.ends_with(".adoc")
}

fn is_docs_only(paths: &[String]) -> bool {
    !paths.is_empty() && paths.iter().all(|path| is_docs_path(path))
}

fn is_test_path(path: &str) -> bool {
    let components: Vec<&str> = path.split('/').collect();
    let in_test_dir = components
        .iter()
        .any(|component| matches!(*component, "tests" | "test" | "__tests__"));
    let file_name = components.last().copied().unwrap_or(path);
    in_test_dir
        || file_name.starts_with("test_")
        || file_name.ends_with("_test.rs")
        || file_name.ends_with("_test.go")
        || file_name.ends_with(".test.ts")
        || file_name.ends_with(".test.tsx")
        || file_name.ends_with(".spec.ts")
        || file_name.ends_with(".spec.tsx")
}

fn scope_for_paths(paths: &[String]) -> Option<String> {
    let mut scopes: Vec<String> = Vec::new();
    for path in paths {
        if let Some(scope) = scope_from_path(path) {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    if scopes.len() == 1 {
        scopes.pop()
    } else {
        None
    }
}

/// Derives a single lowercase scope token from a changed path.
///
/// `crates/<crate>/src/<module>/…` uses `<module>`; crate-level test files use the crate name
/// (with a `dingo-` prefix removed); anything else uses the first path component.
fn scope_from_path(path: &str) -> Option<String> {
    if let Some(after_crates) = path.strip_prefix("crates/") {
        let (crate_name, rest) = after_crates.split_once('/')?;
        if let Some(src_rest) = rest.strip_prefix("src/") {
            return normalize_scope(src_rest.split('/').next()?);
        }
        if rest.starts_with("tests/") || rest.starts_with("test/") {
            return normalize_scope(crate_name.strip_prefix("dingo-").unwrap_or(crate_name));
        }
        return None;
    }
    normalize_scope(path.split('/').next()?)
}

fn normalize_scope(raw: &str) -> Option<String> {
    let stem = raw.rsplit_once('.').map_or(raw, |(stem, _)| stem);
    if stem.is_empty() || matches!(stem, "lib" | "main" | "mod") {
        return None;
    }
    let lower = stem.to_ascii_lowercase();
    if lower.chars().count() > MAX_SCOPE_CHARS {
        return None;
    }
    if !lower
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
    {
        return None;
    }
    Some(lower)
}

/// Returns the summary lines after the line used as the subject, collapsed and truncated.
fn remaining_summary(summary: Option<&str>) -> Option<String> {
    let summary = summary?;
    let mut seen_first = false;
    let rest: Vec<String> = summary
        .lines()
        .filter_map(|line| {
            let cleaned = clean_line(line);
            if cleaned.is_empty() {
                return None;
            }
            if !seen_first {
                seen_first = true;
                return None;
            }
            Some(cleaned)
        })
        .collect();
    if rest.is_empty() {
        return None;
    }
    let joined = rest.join(" ");
    let truncated: String = joined.chars().take(MAX_BODY_SUMMARY_CHARS).collect();
    let truncated = truncated.trim_end();
    if truncated.is_empty() {
        None
    } else {
        Some(truncated.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn build<'a>(
        task: &'a str,
        summary: Option<&'a str>,
        changed_paths: &'a [String],
        attempt: u32,
    ) -> String {
        build_commit_message(&CommitContext {
            task,
            summary,
            changed_paths,
            verified_commands: &[],
            run_id: "run-1234",
            attempt,
            role: "primary",
            provider: "claude",
        })
    }

    #[test]
    fn code_path_gets_feat_and_module_scope() {
        let changed = paths(&["crates/dingo-web/src/web.rs"]);
        let message = build("Add login page", Some("Add login page"), &changed, 1);
        assert_eq!(message.lines().next().unwrap(), "feat(web): Add login page");
    }

    #[test]
    fn docs_only_change_gets_docs_type_without_scope() {
        let changed = paths(&["docs/backlog.md", "docs/guide.md"]);
        let message = build("Update backlog", Some("Update backlog notes"), &changed, 1);
        assert_eq!(
            message.lines().next().unwrap(),
            "docs: Update backlog notes"
        );
        assert!(!message.lines().next().unwrap().contains('('));
    }

    #[test]
    fn tests_only_change_gets_test_type_and_crate_scope() {
        let changed = paths(&["crates/dingo-core/tests/engine.rs"]);
        let message = build("Add coverage", Some("Add engine coverage"), &changed, 1);
        assert_eq!(
            message.lines().next().unwrap(),
            "test(core): Add engine coverage"
        );
    }

    #[test]
    fn keyword_fix_wins_type_scan() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let message = build(
            "Fix crash on retry",
            Some("Fixed crash when retry limit was hit"),
            &changed,
            1,
        );
        assert!(message.starts_with("fix(engine): "), "got: {message}");
    }

    #[test]
    fn legacy_fallback_when_no_subject_text() {
        let changed: Vec<String> = Vec::new();
        let message = build("", Some("###\n\n- "), &changed, 2);
        assert_eq!(message, "dingo: run run-1234 (attempt 2)");
    }

    #[test]
    fn multiple_modules_drop_the_scope() {
        let changed = paths(&[
            "crates/dingo-core/src/engine.rs",
            "crates/dingo-core/src/store.rs",
        ]);
        let message = build(
            "Add retry handling",
            Some("Add retry handling"),
            &changed,
            1,
        );
        assert_eq!(message.lines().next().unwrap(), "feat: Add retry handling");
    }

    #[test]
    fn long_subject_is_truncated_on_a_word_boundary() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let summary =
            "Add comprehensive deterministic commit message generation across every execution path";
        let message = build(summary, Some(summary), &changed, 1);
        let header = message.lines().next().unwrap();
        let subject = header.strip_prefix("feat(engine): ").unwrap();
        assert!(subject.chars().count() <= 50, "subject too long: {subject}");
        assert!(header.chars().count() <= 72, "header too long: {header}");
        assert!(!subject.ends_with(' '));
        assert!(subject.starts_with("Add comprehensive deterministic commit"));
    }

    #[test]
    fn substring_lookalikes_do_not_set_the_type() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        // "latest" contains "test" and "fixtures" contains "fix" as substrings only.
        let latest = build(
            "Add latest changes",
            Some("Add latest changes"),
            &changed,
            1,
        );
        assert!(latest.starts_with("feat(engine): "), "got: {latest}");

        let fixtures = build(
            "Add fixtures for the parser",
            Some("Add fixtures for the parser"),
            &changed,
            1,
        );
        assert!(fixtures.starts_with("feat(engine): "), "got: {fixtures}");
    }

    #[test]
    fn keyword_inflections_still_match() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let fixing = build("Fixes retry crash", Some("Fixes retry crash"), &changed, 1);
        assert!(fixing.starts_with("fix(engine): "), "got: {fixing}");

        let optimizing = build(
            "Optimization of the merge path",
            Some("Optimization of the merge path"),
            &changed,
            1,
        );
        assert!(
            optimizing.starts_with("perf(engine): "),
            "got: {optimizing}"
        );

        let refactoring = build(
            "Refactoring the store",
            Some("Refactoring the store"),
            &changed,
            1,
        );
        assert!(
            refactoring.starts_with("refactor(engine): "),
            "got: {refactoring}"
        );
    }

    #[test]
    fn task_prompt_alone_does_not_force_test_type() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let message = build(
            "Implement retry handling and run the tests",
            Some("Implement retry handling"),
            &changed,
            1,
        );
        assert!(message.starts_with("feat(engine): "), "got: {message}");
    }

    #[test]
    fn long_scope_keeps_header_within_72_chars() {
        let changed = paths(&["crates/dingo-core/src/a_very_long_module_name_here.rs"]);
        let summary = "Refactor the entire module and every caller to the new interface";
        let message = build(summary, Some(summary), &changed, 1);
        let header = message.lines().next().unwrap();
        assert!(header.chars().count() <= 72, "header too long: {header}");
    }

    #[test]
    fn verified_commands_are_listed_as_proof() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let verified = vec![
            "cargo test -p dingo-core".to_owned(),
            "cargo clippy --workspace".to_owned(),
            "cargo fmt --all -- --check".to_owned(),
            "cargo test --workspace".to_owned(),
        ];
        let message = build_commit_message(&CommitContext {
            task: "Fix retry crash",
            summary: Some("Fix retry crash"),
            changed_paths: &changed,
            verified_commands: &verified,
            run_id: "run-1234",
            attempt: 1,
            role: "hunter",
            provider: "claude",
        });
        assert!(message.contains("Verified (4): "), "{message}");
        assert!(message.contains("`cargo test -p dingo-core`"), "{message}");
        assert!(message.contains("+1 more"), "{message}");
        assert!(!message.contains("cargo test --workspace"), "{message}");

        // No verification commands, no line.
        let plain = build("Fix retry crash", Some("Fix retry crash"), &changed, 1);
        assert!(!plain.contains("Verified"), "{plain}");
    }

    #[test]
    fn negated_bug_mention_in_body_does_not_force_fix_type() {
        let changed = paths(&["crates/dingo-core/src/engine.rs"]);
        let message = build(
            "Add summary view",
            Some("Add summary view\nVerified manually, no bugs found."),
            &changed,
            1,
        );
        assert!(message.starts_with("feat(engine): "), "got: {message}");

        let neutral_subject = build(
            "Update summary view",
            Some("Update summary view\nNo bugs found in testing."),
            &changed,
            1,
        );
        assert!(
            neutral_subject.starts_with("feat(engine): "),
            "got: {neutral_subject}"
        );
    }

    #[test]
    fn body_contains_run_line_and_file_list() {
        let changed = paths(&[
            "crates/dingo-core/src/a.rs",
            "crates/dingo-core/src/b.rs",
            "crates/dingo-core/src/c.rs",
            "crates/dingo-core/src/d.rs",
            "crates/dingo-core/src/e.rs",
            "crates/dingo-core/src/f.rs",
            "crates/dingo-core/src/g.rs",
        ]);
        let message = build(
            "Add files",
            Some("Add files\nSecond line of detail"),
            &changed,
            3,
        );
        assert!(message.contains("Run: run-1234 attempt 3 (primary/claude)"));
        assert!(message.contains("Files: 7 changed"));
        assert!(message.contains("- crates/dingo-core/src/a.rs"));
        assert!(message.contains("- crates/dingo-core/src/f.rs"));
        assert!(!message.contains("- crates/dingo-core/src/g.rs"));
        assert!(message.contains("- +1 more"));
        assert!(message.contains("Second line of detail"));
    }
}
