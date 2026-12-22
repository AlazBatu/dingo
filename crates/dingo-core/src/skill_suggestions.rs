//! Skill suggestions mined from cross-session memory ("Bellekten skill önerisi").
//!
//! Memory keeps durable knowledge across sessions. When the same tag or title shows up in
//! several *distinct* sessions, it is a candidate for a reusable skill. Mining is read-only and
//! never activates anything:
//!
//! * [`mine_skill_suggestions`] groups recurring patterns and links the source sessions as
//!   [`SkillEvidence`]. Every produced [`SkillDraft`] starts in [`SkillDraftStatus::Pending`].
//! * [`render_skill_md`] turns a draft into a valid `SKILL.md` (frontmatter plus body with run
//!   citations) without touching the filesystem.
//! * [`approve_and_write_skill_draft`] writes only after an explicit approval, validates the
//!   slug against path traversal, and replaces the file atomically.
//! * [`reject_skill_draft`] retires a draft without writing anything.
//!
//! `Handoff` memories are skipped: they describe transient session state, not repeatable
//! workflows. A memory without a `run_id` cannot cite a source session and is skipped too.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Persisted memory entry that mining reads (alias of [`crate::store::MemoryEntry`]).
pub use crate::store::MemoryEntry as MemoryRecord;
use crate::store::MemoryKind;

const MAX_SLUG_LEN: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 200;

/// Lifecycle of a mined skill draft.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDraftStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
}

impl SkillDraftStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

/// One source session that supports a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEvidence {
    pub run_id: String,
    pub memory_id: i64,
    pub title: String,
    pub updated_at_ms: i64,
}

/// Inactive skill proposal derived from recurring memory patterns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDraft {
    pub name: String,
    pub description: String,
    pub status: SkillDraftStatus,
    pub evidence: Vec<SkillEvidence>,
}

/// Groups recurring patterns across distinct sessions into pending skill drafts.
///
/// A pattern key is the normalized form of every tag on a memory, falling back to the
/// normalized title for tagless entries.
/// A key becomes a draft only when it is supported by at least `min_occurrences` distinct
/// `run_id`s (a value of `0` is treated as `1`). Memories without a `run_id`, and `Handoff`
/// memories, never contribute. Drafts whose slug already matches an installed skill
/// (case- and separator-insensitive) are dropped.
///
/// Results are ordered by skill name so repeated runs produce identical output.
pub fn mine_skill_suggestions(
    memories: &[MemoryRecord],
    existing_skill_names: &[String],
    min_occurrences: usize,
) -> Vec<SkillDraft> {
    let min_occurrences = min_occurrences.max(1);
    let existing: HashSet<String> = existing_skill_names
        .iter()
        .map(|name| slugify(name))
        .filter(|slug| !slug.is_empty())
        .collect();

    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    for memory in memories {
        if matches!(memory.kind, MemoryKind::Handoff) {
            continue;
        }
        let Some(run_id) = memory
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|run_id| !run_id.is_empty())
        else {
            continue;
        };
        for key in pattern_keys(memory) {
            buckets.entry(key).or_default().record(memory, run_id);
        }
    }

    buckets
        .into_iter()
        .filter(|(name, _)| !existing.contains(name))
        .filter_map(|(name, bucket)| bucket.into_draft(name, min_occurrences))
        .collect()
}

/// Renders a draft as a `SKILL.md` document with frontmatter and source session citations.
///
/// The output is not written anywhere; pass it to [`approve_and_write_skill_draft`] (or let
/// that function call this) once the user has reviewed it.
pub fn render_skill_md(draft: &SkillDraft) -> String {
    let description = truncate_chars(&single_line(&draft.description), MAX_DESCRIPTION_CHARS);
    let quoted_description =
        serde_json::to_string(&description).unwrap_or_else(|_| "\"\"".to_owned());

    let mut out = String::new();
    out.push_str("---\n");
    let _ = writeln!(out, "name: {}", draft.name);
    let _ = writeln!(out, "description: {quoted_description}");
    out.push_str("---\n\n");
    let _ = writeln!(out, "# {}", title_from_slug(&draft.name));
    out.push_str("\n## When to use\n\n");
    let sessions = draft.evidence.len();
    let _ = writeln!(
        out,
        "Load this skill when a task resembles the pattern recorded in {sessions} earlier \
         session(s). The citations below are the evidence that the pattern recurs."
    );

    out.push_str("\n## Pattern\n\n");
    let mut seen_titles = HashSet::new();
    for evidence in &draft.evidence {
        let title = single_line(&evidence.title);
        if title.is_empty() || !seen_titles.insert(title.clone()) {
            continue;
        }
        let _ = writeln!(out, "- {title}");
    }
    if seen_titles.is_empty() {
        out.push_str("- Apply the steps that the cited sessions agreed on.\n");
    }

    out.push_str("\n## Source sessions\n\n");
    for evidence in &draft.evidence {
        let title = single_line(&evidence.title);
        let _ = writeln!(
            out,
            "- run `{}` — memory #{} — \"{title}\" — updated {}",
            evidence.run_id,
            evidence.memory_id,
            crate::clock::format_iso8601(evidence.updated_at_ms, 0)
        );
    }

    out.push_str(
        "\n## Notes\n\nMined from cross-session memory. Edit the body before relying on it.\n",
    );
    out
}

/// Writes an approved draft to `<skills_dir>/<slug>/SKILL.md` and returns that path.
///
/// Writing requires the caller to have recorded an explicit approval by setting
/// [`SkillDraft::status`] to [`SkillDraftStatus::Approved`]; pending and rejected drafts are
/// refused. `edited_markdown`, when present, replaces the rendered body (the user-edited
/// version always wins). Both paths are validated for the expected frontmatter and for a safe,
/// direct-child slug; an already installed skill is never overwritten. The file is written to a
/// temporary sibling and renamed into place so a crash cannot leave a half-written `SKILL.md`.
pub fn approve_and_write_skill_draft(
    skills_dir: &Path,
    draft: &mut SkillDraft,
    edited_markdown: Option<&str>,
) -> Result<PathBuf, String> {
    if draft.status != SkillDraftStatus::Approved {
        return Err(format!(
            "skill draft `{}` is {}; review it, then set status to approved before writing",
            draft.name,
            draft.status.as_str()
        ));
    }
    validate_skill_slug(&draft.name)?;

    let skill_path = skills_dir.join(&draft.name).join("SKILL.md");
    if skill_path.exists() {
        return Err(format!(
            "skill `{}` is already installed at {}",
            draft.name,
            skill_path.display()
        ));
    }

    let markdown = edited_markdown.filter(|markdown| !markdown.trim().is_empty());
    let contents = match markdown {
        Some(markdown) => markdown.to_owned(),
        None => render_skill_md(draft),
    };
    validate_skill_markdown(&draft.name, &contents)?;

    write_atomically(&skill_path, &contents)?;
    Ok(skill_path)
}

/// Marks a draft as rejected so it can never be written.
pub fn reject_skill_draft(draft: &mut SkillDraft) {
    draft.status = SkillDraftStatus::Rejected;
}

/// Returns `true` when `slug` is a safe single path component for a skill directory.
pub fn is_safe_skill_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= MAX_SLUG_LEN
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[derive(Default)]
struct Bucket {
    latest_by_run: BTreeMap<String, SkillEvidence>,
}

impl Bucket {
    fn record(&mut self, memory: &MemoryRecord, run_id: &str) {
        let candidate = SkillEvidence {
            run_id: run_id.to_owned(),
            memory_id: memory.id,
            title: single_line(&memory.title),
            updated_at_ms: memory.updated_at_ms,
        };
        match self.latest_by_run.get(run_id) {
            Some(existing) if existing.updated_at_ms >= candidate.updated_at_ms => {}
            _ => {
                self.latest_by_run.insert(run_id.to_owned(), candidate);
            }
        }
    }

    fn into_draft(self, name: String, min_occurrences: usize) -> Option<SkillDraft> {
        if self.latest_by_run.len() < min_occurrences {
            return None;
        }
        let mut evidence: Vec<SkillEvidence> = self.latest_by_run.into_values().collect();
        evidence.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| left.run_id.cmp(&right.run_id))
        });
        let description = describe(&evidence);
        Some(SkillDraft {
            name,
            description,
            status: SkillDraftStatus::Pending,
            evidence,
        })
    }
}

fn pattern_keys(memory: &MemoryRecord) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    for tag in &memory.tags {
        let key = slugify(tag);
        if !key.is_empty() && seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        let title_key = slugify(&memory.title);
        if !title_key.is_empty() {
            keys.push(title_key);
        }
    }
    keys
}

fn describe(evidence: &[SkillEvidence]) -> String {
    let sessions = evidence.len();
    let title = evidence
        .first()
        .map(|entry| truncate_chars(&single_line(&entry.title), 120))
        .unwrap_or_default();
    if title.is_empty() {
        format!("Recurring workflow recorded across {sessions} sessions.")
    } else {
        format!("Recurring workflow from {sessions} sessions: {title}")
    }
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut slug: String = out.trim_matches('-').chars().take(MAX_SLUG_LEN).collect();
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

fn validate_skill_slug(slug: &str) -> Result<(), String> {
    if !is_safe_skill_slug(slug) {
        return Err(format!(
            "unsafe skill name `{slug}`: expected lowercase ASCII letters, digits and single \
             hyphens (no path separators, dots or leading/trailing hyphens)"
        ));
    }
    Ok(())
}

fn validate_skill_markdown(expected_name: &str, contents: &str) -> Result<(), String> {
    let normalized = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return Err("skill markdown must start with `---` frontmatter".to_owned());
    };
    let Some(end) = rest.find("\n---") else {
        return Err("skill markdown frontmatter is not closed with `---`".to_owned());
    };

    let mut name = None;
    let mut has_description = false;
    for line in rest[..end].lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("name:") {
            name = Some(unquote(value.trim()).trim().to_owned());
        } else if let Some(value) = trimmed.strip_prefix("description:") {
            has_description = !unquote(value.trim()).trim().is_empty();
        }
    }

    match name {
        Some(found) if found == expected_name => {}
        Some(found) => {
            return Err(format!(
                "frontmatter name `{found}` does not match draft `{expected_name}`"
            ));
        }
        None => return Err("skill markdown frontmatter is missing `name`".to_owned()),
    }
    if !has_description {
        return Err("skill markdown frontmatter is missing a non-empty `description`".to_owned());
    }
    Ok(())
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn write_atomically(path: &Path, contents: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot write {}: missing parent directory", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create skill directory {}: {error}",
            parent.display()
        )
    })?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("SKILL.md");
    let temp = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = fs::write(&temp, contents).and_then(|()| fs::rename(&temp, path));
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

fn single_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn title_from_slug(slug: &str) -> String {
    let mut title = String::new();
    for word in slug.split('-').filter(|word| !word.is_empty()) {
        if !title.is_empty() {
            title.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            title.extend(first.to_uppercase());
            title.push_str(chars.as_str());
        }
    }
    if title.is_empty() {
        "Skill".to_owned()
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn is_empty(&self) -> bool {
            fs::read_dir(&self.0)
                .expect("read temp dir")
                .next()
                .is_none()
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn memory(
        id: i64,
        run_id: Option<&str>,
        kind: MemoryKind,
        title: &str,
        tags: &[&str],
        updated_at_ms: i64,
    ) -> MemoryRecord {
        MemoryRecord {
            bot_id: None,
            source: "human".to_owned(),
            id,
            project_root: PathBuf::from("/tmp/project"),
            run_id: run_id.map(str::to_owned),
            kind,
            title: title.to_owned(),
            body: String::new(),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            files: Vec::new(),
            pinned: false,
            created_at_ms: updated_at_ms,
            updated_at_ms,
        }
    }

    #[test]
    fn groups_recurring_tags_across_distinct_sessions() {
        let memories = vec![
            memory(
                1,
                Some("run-1"),
                MemoryKind::Decision,
                "Stabilize flaky tests",
                &["flaky-tests"],
                1_000,
            ),
            memory(
                2,
                Some("run-2"),
                MemoryKind::Gotcha,
                "Retry loop hides flakes",
                &["Flaky Tests"],
                2_000,
            ),
            memory(
                3,
                Some("run-3"),
                MemoryKind::Preference,
                "Run suite twice",
                &["flaky-tests"],
                3_000,
            ),
            memory(
                4,
                Some("run-4"),
                MemoryKind::Observation,
                "One-off note",
                &["one-off"],
                4_000,
            ),
        ];

        let drafts = mine_skill_suggestions(&memories, &[], 2);
        assert_eq!(drafts.len(), 1, "only the recurring tag becomes a draft");
        let draft = &drafts[0];
        assert_eq!(draft.name, "flaky-tests");
        assert_eq!(draft.status, SkillDraftStatus::Pending);
        assert_eq!(draft.evidence.len(), 3);
        assert!(draft.description.contains("3 sessions"));
        assert!(draft.description.contains("Run suite twice"));
    }

    #[test]
    fn links_source_sessions_and_keeps_newest_memory_per_run() {
        let memories = vec![
            memory(
                10,
                Some("run-alpha"),
                MemoryKind::Decision,
                "Old note",
                &["cache-eviction"],
                1_000,
            ),
            memory(
                11,
                Some("run-alpha"),
                MemoryKind::Decision,
                "Newer note",
                &["cache-eviction"],
                5_000,
            ),
            memory(
                12,
                Some("run-beta"),
                MemoryKind::Gotcha,
                "Cache stampede",
                &["cache-eviction"],
                3_000,
            ),
        ];

        let drafts = mine_skill_suggestions(&memories, &[], 2);
        assert_eq!(drafts.len(), 1);
        let evidence = &drafts[0].evidence;
        assert_eq!(evidence.len(), 2, "same run counts once");
        assert_eq!(evidence[0].run_id, "run-alpha");
        assert_eq!(evidence[0].memory_id, 11);
        assert_eq!(evidence[0].title, "Newer note");
        assert_eq!(evidence[1].run_id, "run-beta");
        assert_eq!(evidence[1].memory_id, 12);
        assert_eq!(evidence[1].updated_at_ms, 3_000);
        assert!(drafts[0]
            .evidence
            .iter()
            .all(|entry| !entry.run_id.is_empty()));
    }

    #[test]
    fn skips_installed_skills_and_unlinkable_memories() {
        let memories = vec![
            memory(
                20,
                Some("run-1"),
                MemoryKind::Preference,
                "Write tests first",
                &["Test-Driven"],
                1_000,
            ),
            memory(
                21,
                Some("run-2"),
                MemoryKind::Decision,
                "Write tests first",
                &["test driven"],
                2_000,
            ),
            memory(
                22,
                None,
                MemoryKind::Decision,
                "Orphan note",
                &["orphan"],
                3_000,
            ),
            memory(
                23,
                Some("run-3"),
                MemoryKind::Handoff,
                "Orphan note",
                &["orphan"],
                4_000,
            ),
            memory(
                24,
                Some("run-4"),
                MemoryKind::Handoff,
                "Orphan note",
                &["orphan"],
                5_000,
            ),
        ];

        let drafts = mine_skill_suggestions(
            &memories,
            &["test-driven".to_owned(), "unrelated".to_owned()],
            2,
        );
        assert!(drafts.is_empty(), "installed skill and orphans are skipped");

        let without_existing = mine_skill_suggestions(&memories, &[], 2);
        assert_eq!(without_existing.len(), 1);
        assert_eq!(without_existing[0].name, "test-driven");
        assert_eq!(without_existing[0].evidence.len(), 2);
    }

    #[test]
    fn min_occurrences_counts_distinct_sessions_not_rows() {
        let memories = vec![
            memory(
                30,
                Some("run-1"),
                MemoryKind::Decision,
                "One session",
                &["solo"],
                1_000,
            ),
            memory(
                31,
                Some("run-1"),
                MemoryKind::Gotcha,
                "Still one session",
                &["solo"],
                2_000,
            ),
        ];

        assert!(mine_skill_suggestions(&memories, &[], 2).is_empty());
        assert_eq!(mine_skill_suggestions(&memories, &[], 1).len(), 1);
    }

    #[test]
    fn renders_frontmatter_and_source_citations() {
        let memories = vec![
            memory(
                40,
                Some("run-abc"),
                MemoryKind::Decision,
                "Prefer nextest: faster, quieter",
                &["flaky-tests"],
                1_700_000_000_000,
            ),
            memory(
                41,
                Some("run-def"),
                MemoryKind::Gotcha,
                "Serial tests hide races",
                &["flaky-tests"],
                1_700_100_000_000,
            ),
        ];
        let drafts = mine_skill_suggestions(&memories, &[], 2);
        assert_eq!(drafts.len(), 1);

        let markdown = render_skill_md(&drafts[0]);
        validate_skill_markdown("flaky-tests", &markdown).expect("valid SKILL.md");
        assert!(markdown.starts_with("---\nname: flaky-tests\ndescription: \""));
        assert!(markdown.contains("# Flaky Tests"));
        assert!(markdown.contains("run `run-abc` — memory #40"));
        assert!(markdown.contains("run `run-def` — memory #41"));
        assert!(markdown.contains("2023-11-14T22:13:20+00:00"));
        assert!(!markdown.contains("\n\n\n"));
    }

    #[test]
    fn rejects_unsafe_slugs_before_touching_disk() {
        let skills_dir = TempDirGuard::new("dingo-skill-traversal");
        for name in [
            "../escape",
            "..",
            "nested/skill",
            "nested\\skill",
            "Upper",
            "-leading",
            "trailing-",
            "double--hyphen",
            "",
        ] {
            let mut draft = SkillDraft {
                name: name.to_owned(),
                description: "Unsafe".to_owned(),
                status: SkillDraftStatus::Approved,
                evidence: vec![SkillEvidence {
                    run_id: "run-1".to_owned(),
                    memory_id: 1,
                    title: "Unsafe".to_owned(),
                    updated_at_ms: 1_000,
                }],
            };
            let error = approve_and_write_skill_draft(&skills_dir.0, &mut draft, None)
                .expect_err("unsafe slug must be refused");
            assert!(error.contains("unsafe skill name"), "unexpected: {error}");
        }
        assert!(skills_dir.is_empty(), "no directory may be created");
        assert!(is_safe_skill_slug("flaky-tests"));
        assert!(!is_safe_skill_slug("../flaky-tests"));
    }

    #[test]
    fn writes_only_after_explicit_approval_and_never_overwrites() {
        let skills_dir = TempDirGuard::new("dingo-skill-write");
        let memories = vec![
            memory(
                50,
                Some("run-1"),
                MemoryKind::Decision,
                "Pin the toolchain",
                &["toolchain-pinning"],
                1_000,
            ),
            memory(
                51,
                Some("run-2"),
                MemoryKind::Decision,
                "Pin the toolchain",
                &["toolchain-pinning"],
                2_000,
            ),
        ];
        let mut draft = mine_skill_suggestions(&memories, &[], 2)
            .pop()
            .expect("draft mined");
        assert_eq!(draft.status, SkillDraftStatus::Pending);

        let pending_error =
            approve_and_write_skill_draft(&skills_dir.0, &mut draft, None).expect_err("pending");
        assert!(pending_error.contains("pending"));
        assert!(skills_dir.is_empty(), "pending drafts write nothing");

        reject_skill_draft(&mut draft);
        assert_eq!(draft.status, SkillDraftStatus::Rejected);
        let rejected_error =
            approve_and_write_skill_draft(&skills_dir.0, &mut draft, None).expect_err("rejected");
        assert!(rejected_error.contains("rejected"));
        assert!(skills_dir.is_empty());

        draft.status = SkillDraftStatus::Approved;
        let path =
            approve_and_write_skill_draft(&skills_dir.0, &mut draft, None).expect("approved write");
        assert_eq!(path, skills_dir.0.join("toolchain-pinning/SKILL.md"));
        let written = fs::read_to_string(&path).expect("read skill");
        validate_skill_markdown("toolchain-pinning", &written).expect("valid skill");
        assert!(written.contains("run `run-1`"));
        assert!(written.contains("run `run-2`"));
        assert_eq!(draft.status, SkillDraftStatus::Approved);

        let leftovers: Vec<PathBuf> = fs::read_dir(skills_dir.0.join("toolchain-pinning"))
            .expect("read skill dir")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary file must be renamed away");

        let overwrite = approve_and_write_skill_draft(&skills_dir.0, &mut draft, None)
            .expect_err("existing skill is protected");
        assert!(overwrite.contains("already installed"));
    }

    #[test]
    fn edited_markdown_wins_and_must_match_the_draft_name() {
        let skills_dir = TempDirGuard::new("dingo-skill-edited");
        let mut draft = SkillDraft {
            name: "review-loop".to_owned(),
            description: "Generated description".to_owned(),
            status: SkillDraftStatus::Approved,
            evidence: vec![SkillEvidence {
                run_id: "run-9".to_owned(),
                memory_id: 90,
                title: "Review loop".to_owned(),
                updated_at_ms: 1_000,
            }],
        };

        let mismatched = "---\nname: other-skill\ndescription: Nope\n---\nBody\n";
        let error = approve_and_write_skill_draft(&skills_dir.0, &mut draft, Some(mismatched))
            .expect_err("name mismatch");
        assert!(error.contains("does not match draft"));
        assert!(skills_dir.is_empty());

        let missing_description = "---\nname: review-loop\ndescription:\n---\nBody\n";
        assert!(approve_and_write_skill_draft(
            &skills_dir.0,
            &mut draft,
            Some(missing_description)
        )
        .is_err());
        assert!(skills_dir.is_empty());

        let edited = "---\nname: review-loop\ndescription: \"User edited copy\"\n---\n# Review\n\nEdited body.\n";
        let path = approve_and_write_skill_draft(&skills_dir.0, &mut draft, Some(edited))
            .expect("edited write");
        assert_eq!(fs::read_to_string(path).expect("read edited skill"), edited);
        assert_eq!(draft.status, SkillDraftStatus::Approved);
    }
}
