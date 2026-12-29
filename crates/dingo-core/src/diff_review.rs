//! Unified diff parsing, review decision tracking, and persistence for Dingo.
//!
//! Parses standard `git diff` and plain unified diff outputs into structured
//! [`DiffFile`] / [`DiffHunk`] / [`DiffLine`] models, resolves per-hunk and
//! per-file review decisions, summarizes merge readiness, and persists review
//! state atomically under `<data_dir>/diff-reviews/<run_id>.json`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const DIFF_REVIEWS_DIR: &str = "diff-reviews";
const MAX_RUN_ID_LEN: usize = 128;

/// File-level change status parsed from a unified diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Binary,
}

/// Line classification inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Add,
    Delete,
    Meta,
}

/// Single line inside a [`DiffHunk`] with resolved old/new 1-based line numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

/// A contiguous hunk within a [`DiffFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub id: String,
    pub header: String,
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
}

/// Parsed diff representation for a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: DiffFileStatus,
    pub additions: usize,
    pub deletions: usize,
    pub hunks: Vec<DiffHunk>,
}

/// Watchdog decision for a file or hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    #[default]
    Pending,
    Approved,
    Rejected,
}

/// Persisted diff review state for a single run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReviewState {
    pub run_id: String,
    #[serde(default)]
    pub file_decisions: BTreeMap<String, ReviewDecision>,
    #[serde(default)]
    pub hunk_decisions: BTreeMap<String, ReviewDecision>,
    #[serde(default)]
    pub comments: BTreeMap<String, String>,
    /// What each decided or commented change looked like, under the key of the decision.
    #[serde(default)]
    pub marks: BTreeMap<String, Mark>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

/// How to find a change again after the agent has worked on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    path: String,
    /// Its added and deleted lines, each with its sign.
    lines: Vec<String>,
    /// Which one it is of several in the file that look the same.
    nth: usize,
    /// The mark is about the file as a whole.
    whole_file: bool,
}

fn changed_lines<'a>(hunks: impl IntoIterator<Item = &'a DiffHunk>) -> Vec<String> {
    hunks
        .into_iter()
        .flat_map(|hunk| &hunk.lines)
        .filter_map(|line| match line.kind {
            DiffLineKind::Add => Some(format!("+{}", line.text)),
            DiffLineKind::Delete => Some(format!("-{}", line.text)),
            DiffLineKind::Context | DiffLineKind::Meta => None,
        })
        .collect()
}

impl Mark {
    /// The hunk that is this change and nothing else.
    fn same<'a>(&self, files: &'a [DiffFile]) -> Option<&'a DiffHunk> {
        (files.iter().filter(|file| file.path == self.path))
            .flat_map(|file| &file.hunks)
            .filter(|hunk| changed_lines([*hunk]) == self.lines)
            .nth(self.nth)
    }

    /// A hunk that still has this change in it, next to others, or in a file with a new name.
    fn within<'a>(&self, files: &'a [DiffFile]) -> Option<&'a DiffHunk> {
        let holds = |hunk: &DiffHunk, change: &[&String]| {
            changed_lines([hunk])
                .windows(change.len())
                .any(|window| window.iter().eq(change.iter().copied()))
        };
        let all: Vec<&String> = self.lines.iter().collect();
        let own = files.iter().filter(|file| file.path == self.path);
        if let Some(hunk) = (own.clone().flat_map(|file| &file.hunks))
            .rfind(|hunk| !all.is_empty() && holds(hunk, &all))
        {
            return Some(hunk);
        }
        // Git shows a renamed file as one that is gone and one that is new.
        let gone = own
            .clone()
            .all(|file| file.status == DiffFileStatus::Deleted);
        let added: Vec<&String> = all.into_iter().filter(|l| l.starts_with('+')).collect();
        // A lone brace is in every new file.
        let telling = |line: &&String| line.chars().filter(|c| c.is_alphanumeric()).count() >= 3;
        if !gone || !added.iter().any(telling) {
            return None;
        }
        (files.iter())
            .filter(|file| file.status == DiffFileStatus::Added)
            .flat_map(|file| &file.hunks)
            .rfind(|hunk| holds(hunk, &added))
    }
}

impl DiffReviewState {
    /// Creates an empty review state for `run_id`.
    pub fn new(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            file_decisions: BTreeMap::new(),
            hunk_decisions: BTreeMap::new(),
            comments: BTreeMap::new(),
            marks: BTreeMap::new(),
            updated_at_ms: 0,
        }
    }

    /// Remembers what every decision in this state is about.
    pub fn mark(&mut self, files: &[DiffFile]) {
        self.marks.clear();
        for file in files {
            self.marks.insert(
                file.path.clone(),
                Mark {
                    path: file.path.clone(),
                    lines: changed_lines(&file.hunks),
                    nth: 0,
                    whole_file: true,
                },
            );
            let mut seen: BTreeMap<Vec<String>, usize> = BTreeMap::new();
            for hunk in &file.hunks {
                let lines = changed_lines([hunk]);
                let count = seen.entry(lines.clone()).or_default();
                let nth = *count;
                *count += 1;
                self.marks.insert(
                    hunk.id.clone(),
                    Mark {
                        path: file.path.clone(),
                        lines,
                        nth,
                        whole_file: false,
                    },
                );
            }
        }
        let decided = |key: &String| {
            self.file_decisions.contains_key(key)
                || self.hunk_decisions.contains_key(key)
                || self.comments.contains_key(key)
        };
        self.marks.retain(|key, _| decided(key));
    }

    /// Moves each decision to where its change is in `files` now. A decision about a change that
    /// the agent has since altered or taken back is over. A rejection goes further than an
    /// approval: it stays as long as the rejected lines are there, also next to new changes or
    /// in a renamed file, and it wins over an approval in the same place.
    pub fn settle(&mut self, files: &[DiffFile]) {
        if self.marks.is_empty() {
            // Saved by a version that kept no marks: the positions are all there is.
            return;
        }
        let old = std::mem::replace(self, Self::new(self.run_id.clone()));
        self.updated_at_ms = old.updated_at_ms;
        let mut rejected = Vec::new();
        for (key, mark) in &old.marks {
            let comment = old.comments.get(key);
            if mark.whole_file {
                let same = files.iter().find(|file| {
                    file.path == mark.path && changed_lines(&file.hunks) == mark.lines
                });
                let Some(file) = same else {
                    continue;
                };
                if let Some(decision) = old.file_decisions.get(key) {
                    self.file_decisions.insert(file.path.clone(), *decision);
                }
                if let Some(comment) = comment {
                    self.comments.insert(file.path.clone(), comment.clone());
                }
                continue;
            }
            let decision = old.hunk_decisions.get(key).copied();
            let mut hunk = mark.same(files);
            if decision == Some(ReviewDecision::Rejected) {
                hunk = hunk.or_else(|| mark.within(files));
                rejected.extend(hunk.map(|hunk| hunk.id.clone()));
            }
            let Some(hunk) = hunk else {
                continue;
            };
            if let Some(decision) = decision {
                self.hunk_decisions.insert(hunk.id.clone(), decision);
            }
            if let Some(comment) = comment {
                self.comments.insert(hunk.id.clone(), comment.clone());
            }
        }
        for id in rejected {
            self.hunk_decisions.insert(id, ReviewDecision::Rejected);
        }
        self.mark(files);
    }
}

/// Aggregate review progress across a parsed diff.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReviewSummary {
    pub total_files: usize,
    pub total_hunks: usize,
    pub approved_hunks: usize,
    pub rejected_hunks: usize,
    pub pending_hunks: usize,
    pub ready_to_merge: bool,
}

struct PendingFile {
    path: String,
    old_path: Option<String>,
    status: DiffFileStatus,
    additions: usize,
    deletions: usize,
    hunks: Vec<DiffHunk>,
    saw_plus_plus_plus: bool,
    in_binary_patch: bool,
}

impl PendingFile {
    fn new(path: String) -> Self {
        Self {
            path,
            old_path: None,
            status: DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            hunks: Vec::new(),
            saw_plus_plus_plus: false,
            in_binary_patch: false,
        }
    }

    fn finish(self) -> DiffFile {
        DiffFile {
            path: self.path,
            old_path: self.old_path,
            status: self.status,
            additions: self.additions,
            deletions: self.deletions,
            hunks: self.hunks,
        }
    }
}

struct ActiveHunk {
    hunk: DiffHunk,
    cur_old: usize,
    cur_new: usize,
    old_rem: usize,
    new_rem: usize,
}

impl ActiveHunk {
    fn from_header(file_idx: usize, hunk_idx: usize, line: &str) -> Option<Self> {
        let (old_start, old_count, new_start, new_count) = parse_hunk_header(line)?;
        Some(Self {
            hunk: DiffHunk {
                id: format!("{file_idx}:{hunk_idx}"),
                header: line.to_owned(),
                old_start,
                old_count,
                new_start,
                new_count,
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
            },
            cur_old: old_start,
            cur_new: new_start,
            old_rem: old_count,
            new_rem: new_count,
        })
    }

    fn is_expecting_body(&self) -> bool {
        self.old_rem > 0 || self.new_rem > 0
    }

    fn push_line(
        &mut self,
        line: &str,
        file_additions: &mut usize,
        file_deletions: &mut usize,
    ) -> bool {
        if let Some(rest) = line.strip_prefix(' ') {
            self.hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(self.cur_old),
                new_line: Some(self.cur_new),
                text: rest.to_owned(),
            });
            self.cur_old += 1;
            self.cur_new += 1;
            self.old_rem = self.old_rem.saturating_sub(1);
            self.new_rem = self.new_rem.saturating_sub(1);
            true
        } else if let Some(rest) = line.strip_prefix('+') {
            self.hunk.lines.push(DiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(self.cur_new),
                text: rest.to_owned(),
            });
            self.cur_new += 1;
            self.new_rem = self.new_rem.saturating_sub(1);
            self.hunk.additions += 1;
            *file_additions += 1;
            true
        } else if let Some(rest) = line.strip_prefix('-') {
            self.hunk.lines.push(DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(self.cur_old),
                new_line: None,
                text: rest.to_owned(),
            });
            self.cur_old += 1;
            self.old_rem = self.old_rem.saturating_sub(1);
            self.hunk.deletions += 1;
            *file_deletions += 1;
            true
        } else if line.starts_with('\\') {
            self.hunk.lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                old_line: None,
                new_line: None,
                text: line.to_owned(),
            });
            true
        } else if line.is_empty() && self.old_rem > 0 && self.new_rem > 0 {
            self.hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(self.cur_old),
                new_line: Some(self.cur_new),
                text: String::new(),
            });
            self.cur_old += 1;
            self.cur_new += 1;
            self.old_rem = self.old_rem.saturating_sub(1);
            self.new_rem = self.new_rem.saturating_sub(1);
            true
        } else {
            false
        }
    }
}

/// Parses a `git diff` or plain unified diff into a list of [`DiffFile`] records.
pub fn parse_unified_diff(diff: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current_file: Option<PendingFile> = None;
    let mut current_hunk: Option<ActiveHunk> = None;

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_hunk(&mut current_file, &mut current_hunk);
            flush_file(&mut files, &mut current_file);

            let (old_path, new_path) = parse_git_diff_header_paths(rest);
            let initial_path = if new_path.is_empty() {
                old_path
            } else {
                new_path
            };
            current_file = Some(PendingFile::new(initial_path));
            continue;
        }

        if let Some(hunk) = current_hunk.as_mut() {
            let is_body_candidate = hunk.is_expecting_body() || line.starts_with('\\');
            if is_body_candidate {
                if let Some(file) = current_file.as_mut() {
                    if hunk.push_line(line, &mut file.additions, &mut file.deletions) {
                        continue;
                    }
                }
            }
            flush_hunk(&mut current_file, &mut current_hunk);
        }

        if current_file
            .as_ref()
            .is_some_and(|file| file.in_binary_patch)
        {
            continue;
        }

        if line.starts_with("@@ ") {
            if let Some(file) = current_file.as_mut() {
                let file_idx = files.len();
                let hunk_idx = file.hunks.len();
                if let Some(hunk) = ActiveHunk::from_header(file_idx, hunk_idx, line) {
                    current_hunk = Some(hunk);
                    continue;
                }
            }
        }

        if let Some(old_spec) = line.strip_prefix("--- ") {
            let parsed_old = parse_header_path(old_spec, "a/");
            let start_new_file = match current_file.as_ref() {
                None => true,
                Some(file) => !file.hunks.is_empty() || file.saw_plus_plus_plus,
            };
            if start_new_file {
                flush_file(&mut files, &mut current_file);
                let initial_path = if parsed_old == "/dev/null" {
                    String::new()
                } else {
                    parsed_old.clone()
                };
                let mut file = PendingFile::new(initial_path);
                if parsed_old == "/dev/null" {
                    file.status = DiffFileStatus::Added;
                }
                current_file = Some(file);
            } else if let Some(file) = current_file.as_mut() {
                if parsed_old == "/dev/null" {
                    if file.status != DiffFileStatus::Binary {
                        file.status = DiffFileStatus::Added;
                    }
                } else if file.path.is_empty() {
                    file.path = parsed_old;
                }
            }
            continue;
        }

        if let Some(new_spec) = line.strip_prefix("+++ ") {
            if let Some(file) = current_file.as_mut() {
                file.saw_plus_plus_plus = true;
                let parsed_new = parse_header_path(new_spec, "b/");
                if parsed_new == "/dev/null" {
                    if file.status != DiffFileStatus::Binary {
                        file.status = DiffFileStatus::Deleted;
                    }
                } else {
                    file.path = parsed_new;
                }
            }
            continue;
        }

        let Some(file) = current_file.as_mut() else {
            continue;
        };

        if line.starts_with("new file mode ") {
            if file.status != DiffFileStatus::Binary {
                file.status = DiffFileStatus::Added;
            }
        } else if line.starts_with("deleted file mode ") {
            if file.status != DiffFileStatus::Binary {
                file.status = DiffFileStatus::Deleted;
            }
        } else if let Some(from_path) = line.strip_prefix("rename from ") {
            file.old_path = Some(unquote_git_path(from_path.trim()));
            if file.status != DiffFileStatus::Binary {
                file.status = DiffFileStatus::Renamed;
            }
        } else if let Some(to_path) = line.strip_prefix("rename to ") {
            file.path = unquote_git_path(to_path.trim());
            if file.status != DiffFileStatus::Binary {
                file.status = DiffFileStatus::Renamed;
            }
        } else if line == "GIT binary patch" {
            file.status = DiffFileStatus::Binary;
            file.in_binary_patch = true;
        } else if let Some(rest) = line.strip_prefix("Binary files ") {
            file.status = DiffFileStatus::Binary;
            if let Some((old_bin, new_bin)) = parse_binary_diff_paths(rest) {
                if new_bin != "/dev/null" {
                    file.path = new_bin;
                } else if old_bin != "/dev/null" {
                    file.path = old_bin;
                }
            }
        }
    }

    flush_hunk(&mut current_file, &mut current_hunk);
    flush_file(&mut files, &mut current_file);
    files
}

fn flush_hunk(current_file: &mut Option<PendingFile>, current_hunk: &mut Option<ActiveHunk>) {
    if let (Some(file), Some(active)) = (current_file.as_mut(), current_hunk.take()) {
        file.hunks.push(active.hunk);
    }
}

fn flush_file(files: &mut Vec<DiffFile>, current_file: &mut Option<PendingFile>) {
    if let Some(file) = current_file.take() {
        files.push(file.finish());
    }
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find("@@")?;
    let range_spec = rest[..end].trim();
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?;
    let new_part = parts.next()?;
    let (old_start, old_count) = parse_hunk_range(old_part, '-')?;
    let (new_start, new_count) = parse_hunk_range(new_part, '+')?;
    Some((old_start, old_count, new_start, new_count))
}

fn parse_hunk_range(token: &str, prefix: char) -> Option<(usize, usize)> {
    let body = token.strip_prefix(prefix)?;
    if let Some((start, count)) = body.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((body.parse().ok()?, 1))
    }
}

fn parse_header_path(spec: &str, git_prefix: &str) -> String {
    let path_only = spec.split('\t').next().unwrap_or(spec).trim();
    let unquoted = unquote_git_path(path_only);
    strip_git_prefix(&unquoted, git_prefix)
}

fn parse_git_diff_header_paths(rest: &str) -> (String, String) {
    let trimmed = rest.trim_start();
    if trimmed.starts_with('"') {
        if let Some((first, after_first)) = take_quoted_token(trimmed) {
            let second_raw = after_first.trim_start();
            let second = if second_raw.starts_with('"') {
                take_quoted_token(second_raw)
                    .map(|(tok, _)| tok)
                    .unwrap_or_else(|| unquote_git_path(second_raw))
            } else {
                second_raw.to_owned()
            };
            return (
                strip_git_prefix(&first, "a/"),
                strip_git_prefix(&second, "b/"),
            );
        }
    }

    if let Some(idx) = trimmed.find(" \"b/") {
        let first = unquote_git_path(trimmed[..idx].trim());
        let second = unquote_git_path(trimmed[idx + 1..].trim());
        return (
            strip_git_prefix(&first, "a/"),
            strip_git_prefix(&second, "b/"),
        );
    }

    if let Some(idx) = trimmed.find(" b/") {
        let first = unquote_git_path(trimmed[..idx].trim());
        let second = unquote_git_path(trimmed[idx + 1..].trim());
        return (
            strip_git_prefix(&first, "a/"),
            strip_git_prefix(&second, "b/"),
        );
    }

    if let Some((first, second)) = trimmed.split_once(' ') {
        return (
            strip_git_prefix(&unquote_git_path(first.trim()), "a/"),
            strip_git_prefix(&unquote_git_path(second.trim()), "b/"),
        );
    }

    (
        strip_git_prefix(&unquote_git_path(trimmed), "a/"),
        String::new(),
    )
}

fn parse_binary_diff_paths(rest: &str) -> Option<(String, String)> {
    let body = rest.strip_suffix(" differ")?;
    let (old_raw, new_raw) = body.split_once(" and ")?;
    let old_path = strip_git_prefix(&unquote_git_path(old_raw.trim()), "a/");
    let new_path = strip_git_prefix(&unquote_git_path(new_raw.trim()), "b/");
    Some((old_path, new_path))
}

fn strip_git_prefix(path: &str, prefix: &str) -> String {
    if path == "/dev/null" {
        return path.to_owned();
    }
    path.strip_prefix(prefix).unwrap_or(path).to_owned()
}

fn take_quoted_token(input: &str) -> Option<(String, &str)> {
    let inner = input.strip_prefix('"')?;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            let full = &input[..=idx + 1];
            let rem = &inner[idx + 1..];
            return Some((unquote_git_path(full), rem));
        }
    }
    None
}

fn unquote_git_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut out = Vec::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'0'..=b'7'
                    if i + 3 < bytes.len()
                        && (b'0'..=b'7').contains(&bytes[i + 2])
                        && (b'0'..=b'7').contains(&bytes[i + 3]) =>
                {
                    let val = (bytes[i + 1] - b'0') * 64
                        + (bytes[i + 2] - b'0') * 8
                        + (bytes[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolves the effective [`ReviewDecision`] for a hunk.
///
/// Precedence: hunk-level override > file-level decision > [`ReviewDecision::Pending`].
pub fn effective_hunk_decision(
    state: &DiffReviewState,
    file_path: &str,
    hunk_id: &str,
) -> ReviewDecision {
    if let Some(&decision) = state.hunk_decisions.get(hunk_id) {
        return decision;
    }
    if let Some(&decision) = state.file_decisions.get(file_path) {
        return decision;
    }
    ReviewDecision::Pending
}

/// Summarizes review progress and merge readiness across `files` under `state`.
pub fn summarize_review(files: &[DiffFile], state: &DiffReviewState) -> DiffReviewSummary {
    let mut summary = DiffReviewSummary {
        total_files: files.len(),
        ..DiffReviewSummary::default()
    };
    let mut all_hunkless_approved = true;

    for file in files {
        if file.hunks.is_empty() {
            let file_decision = state
                .file_decisions
                .get(&file.path)
                .copied()
                .unwrap_or(ReviewDecision::Pending);
            if file_decision != ReviewDecision::Approved {
                all_hunkless_approved = false;
            }
            continue;
        }

        for hunk in &file.hunks {
            summary.total_hunks += 1;
            match effective_hunk_decision(state, &file.path, &hunk.id) {
                ReviewDecision::Approved => summary.approved_hunks += 1,
                ReviewDecision::Rejected => summary.rejected_hunks += 1,
                ReviewDecision::Pending => summary.pending_hunks += 1,
            }
        }
    }

    summary.ready_to_merge = !files.is_empty()
        && all_hunkless_approved
        && summary.rejected_hunks == 0
        && summary.pending_hunks == 0;
    summary
}

/// What keeps `run` from being merged: a subagent that waits in its files, or changes that the user
/// rejected.
/// A review that cannot be read holds the merge back too, since it may hold a rejection.
pub fn merge_objection(data_dir: &Path, run: &crate::store::RunRecord) -> Option<String> {
    let waits = run.worktree_path.as_deref().map(|folder| {
        crate::store::SqliteStore::open(&data_dir.join("state.db"))
            .and_then(|store| store.waits_in_worktree(&run.id, folder))
    });
    match waits {
        Some(Ok(true)) => {
            return Some(
                "A subagent of this session waits to go on in these files, and merging removes them. Stop it or let it finish, then merge."
                    .to_owned(),
            )
        }
        Some(Err(err)) => return Some(format!("Cannot see whether a subagent waits: {err}")),
        Some(Ok(false)) | None => {}
    }
    let mut state = match load_diff_review(data_dir, &run.id) {
        Ok(state) => state,
        Err(_) => {
            return Some(
                "Your review of these changes cannot be read. Approve or reject one of them again, then merge."
                    .to_owned(),
            )
        }
    };
    let rejected = |state: &DiffReviewState| {
        (state.hunk_decisions.values())
            .chain(state.file_decisions.values())
            .any(|decision| *decision == ReviewDecision::Rejected)
    };
    if !rejected(&state) {
        return None;
    }
    let (branch, base) = (run.branch_name.as_deref()?, run.base_branch.as_deref()?);
    let diff = match crate::workspace::diff_worktree_branch(&run.project_root, base, branch, false)
    {
        Ok(diff) => diff,
        Err(err) => {
            return Some(format!(
                "Cannot compare these changes with your review: {err}"
            ))
        }
    };
    let files = parse_unified_diff(&diff);
    state.settle(&files);
    let summary = summarize_review(&files, &state);
    let whole_files = files
        .iter()
        .filter(|file| file.hunks.is_empty())
        .filter(|file| state.file_decisions.get(&file.path) == Some(&ReviewDecision::Rejected))
        .count();
    match summary.rejected_hunks + whole_files {
        0 => None,
        1 => Some(
            "You rejected 1 of these changes. Ask the agent to change it, or approve it, and merge again."
                .to_owned(),
        ),
        n => Some(format!(
            "You rejected {n} of these changes. Ask the agent to change them, or approve them, and merge again."
        )),
    }
}

/// Validates that `run_id` is safe for use as a filename under `diff-reviews/`.
///
/// Rejects empty strings, overly long identifiers, path separators, `.` / `..`,
/// and any byte outside ASCII `[A-Za-z0-9_-]`.
fn validate_run_id(run_id: &str) -> io::Result<&str> {
    if run_id.is_empty() || run_id.len() > MAX_RUN_ID_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid run_id length: {}", run_id.len()),
        ));
    }
    if !run_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid run_id '{run_id}': only ASCII letters, digits, '-' and '_' are allowed"
            ),
        ));
    }
    Ok(run_id)
}

fn review_file_path(data_dir: &Path, run_id: &str) -> io::Result<PathBuf> {
    let safe_id = validate_run_id(run_id)?;
    Ok(data_dir
        .join(DIFF_REVIEWS_DIR)
        .join(format!("{safe_id}.json")))
}

/// Loads persisted [`DiffReviewState`] from `<data_dir>/diff-reviews/<run_id>.json`.
///
/// Returns an empty [`DiffReviewState`] when no review file exists yet.
pub fn load_diff_review(data_dir: &Path, run_id: &str) -> io::Result<DiffReviewState> {
    let path = review_file_path(data_dir, run_id)?;
    let raw = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(DiffReviewState::new(run_id));
        }
        Err(err) => return Err(err),
    };
    serde_json::from_str(&raw).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid diff review JSON in '{}': {err}", path.display()),
        )
    })
}

/// A private session has no branch and so no diff. Notes about one would keep what the user wrote.
fn refuse_in_private(data_dir: &Path, run_id: &str) -> io::Result<()> {
    let state = data_dir.join("state.db");
    if !state.is_file() {
        return Ok(());
    }
    let run = crate::store::SqliteStore::open(&state).and_then(|store| store.get_run(run_id));
    let Some(run) = run.map_err(io::Error::other)? else {
        return Ok(());
    };
    crate::private_chat::refuse_to_keep(data_dir, &run.project_root, "A review")
        .map_err(io::Error::other)
}

/// Persists `state` atomically to `<data_dir>/diff-reviews/<run_id>.json`.
pub fn save_diff_review(data_dir: &Path, state: &DiffReviewState) -> io::Result<()> {
    let path = review_file_path(data_dir, &state.run_id)?;
    refuse_in_private(data_dir, &state.run_id)?;
    let json = serde_json::to_string_pretty(state).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to serialize diff review state: {err}"),
        )
    })?;
    write_atomic(&path, &json)
}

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
        .unwrap_or("diff-review");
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

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dingo-diff-review-{label}-{}",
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

    #[test]
    fn a_decision_stays_with_its_change_and_ends_when_the_agent_alters_it() {
        let diff = |hunks: &[(usize, &str)]| {
            let mut out = String::from("diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n");
            for (line, text) in hunks {
                out.push_str(&format!("@@ -{line},1 +{line},1 @@\n-old\n+{text}\n"));
            }
            parse_unified_diff(&out)
        };
        let before = diff(&[(1, "one"), (20, "two")]);
        let mut state = DiffReviewState::new("r");
        state
            .hunk_decisions
            .insert("0:1".into(), ReviewDecision::Rejected);
        state.comments.insert("0:1".into(), "why".into());
        state.mark(&before);
        let decided = |files: &[DiffFile]| {
            let mut state = state.clone();
            state.settle(files);
            (state.hunk_decisions, state.comments)
        };
        let at = |id: &str| {
            (
                BTreeMap::from([(id.to_owned(), ReviewDecision::Rejected)]),
                BTreeMap::from([(id.to_owned(), "why".to_owned())]),
            )
        };
        assert_eq!(decided(&before), at("0:1"));
        // The first change is gone and the second one moved.
        assert_eq!(decided(&diff(&[(25, "two")])), at("0:0"));
        assert_eq!(decided(&diff(&[(1, "one"), (20, "better")])).0.len(), 0);

        // Two changes that look the same keep decisions of their own.
        let twins = diff(&[(1, "one"), (20, "one")]);
        let mut state = DiffReviewState::new("r");
        let decide = |state: &mut DiffReviewState, id: &str, decision| {
            state.hunk_decisions.insert(id.into(), decision);
        };
        decide(&mut state, "0:0", ReviewDecision::Rejected);
        decide(&mut state, "0:1", ReviewDecision::Approved);
        state.mark(&twins);
        let before = state.clone();
        state.settle(&twins);
        assert_eq!(state, before);
        let mut second = DiffReviewState::new("r");
        decide(&mut second, "0:1", ReviewDecision::Rejected);
        second.mark(&twins);
        second.settle(&diff(&[(1, "one")]));
        assert_eq!(second.hunk_decisions["0:0"], ReviewDecision::Rejected);
        // The agent takes one of two back: what is left may be the rejected one.
        let many: Vec<(usize, &str)> = (0..11)
            .map(|n| (n * 10 + 1, ["one", "x"][usize::from(n % 8 != 2)]))
            .collect();
        let files = diff(&many);
        let mut state = DiffReviewState::new("r");
        decide(&mut state, "0:2", ReviewDecision::Approved);
        decide(&mut state, "0:10", ReviewDecision::Rejected);
        state.mark(&files);
        state.settle(&diff(&many[..10]));
        assert_eq!(state.hunk_decisions["0:2"], ReviewDecision::Rejected);

        // Rejected lines that now stand next to a new change, or in a renamed file.
        let mut state = DiffReviewState::new("r");
        decide(&mut state, "0:0", ReviewDecision::Rejected);
        state.mark(&diff(&[(1, "bad")]));
        let joined = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,4 @@\n-old\n+bad\n same\n-x\n+y\n+z\n";
        let renamed = "diff --git a/b.rs b/b.rs\nnew file mode 100644\n--- /dev/null\n+++ b/b.rs\n@@ -0,0 +1,2 @@\n+bad\n+more\n";
        let moved = format!("diff --git a/a.rs b/a.rs\ndeleted file mode 100644\n--- a/a.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n{renamed}");
        let fixed = joined.replace("+bad", "+good");
        for (text, stays) in [
            (joined, true),
            (renamed, true),
            (&moved, true),
            (&fixed, false),
        ] {
            let mut state = state.clone();
            state.settle(&parse_unified_diff(text));
            assert_eq!(state.hunk_decisions.len(), usize::from(stays), "{text}");
        }

        let before = diff(&[(1, "one"), (20, "two")]);

        let mut whole = DiffReviewState::new("r");
        whole
            .file_decisions
            .insert("a.rs".into(), ReviewDecision::Rejected);
        whole.mark(&before);
        whole.settle(&before);
        assert_eq!(whole.file_decisions.len(), 1);
        whole.settle(&diff(&[(1, "one")]));
        assert_eq!(whole.file_decisions.len(), 0);
    }

    #[test]
    fn parses_multi_file_git_diff_with_added_modified_deleted_renamed_and_binary() {
        let diff = "\
diff --git a/src/new_mod.rs b/src/new_mod.rs
new file mode 100644
index 0000000..1111111
--- /dev/null
+++ b/src/new_mod.rs
@@ -0,0 +1,3 @@
+pub fn hello() -> &'static str {
+    \"hi\"
+}
diff --git a/src/lib.rs b/src/lib.rs
index 2222222..3333333 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 pub mod a;
+pub mod new_mod;
 pub mod b;
-// old comment
+pub mod c;
@@ -20 +21,2 @@ fn tail() {
-    old();
+    new_one();
+    new_two();
 }
diff --git a/src/obsolete.rs b/src/obsolete.rs
deleted file mode 100644
index 4444444..0000000
--- a/src/obsolete.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-fn dead() {}
-const X: i32 = 1;
diff --git a/src/old_name.rs b/src/new_name.rs
similarity index 80%
rename from src/old_name.rs
rename to src/new_name.rs
index 5555555..6666666 100644
--- a/src/old_name.rs
+++ b/src/new_name.rs
@@ -1,2 +1,2 @@
-pub const V: i32 = 1;
+pub const V: i32 = 2;
 pub fn keep() {}
diff --git a/assets/logo.png b/assets/logo.png
index 7777777..8888888 100644
Binary files a/assets/logo.png and b/assets/logo.png differ
";

        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 5);

        // 0: Added file
        let f0 = &files[0];
        assert_eq!(f0.path, "src/new_mod.rs");
        assert_eq!(f0.old_path, None);
        assert_eq!(f0.status, DiffFileStatus::Added);
        assert_eq!(f0.additions, 3);
        assert_eq!(f0.deletions, 0);
        assert_eq!(f0.hunks.len(), 1);
        assert_eq!(f0.hunks[0].id, "0:0");
        assert_eq!(f0.hunks[0].old_start, 0);
        assert_eq!(f0.hunks[0].old_count, 0);
        assert_eq!(f0.hunks[0].new_start, 1);
        assert_eq!(f0.hunks[0].new_count, 3);

        // 1: Modified file with two hunks (including omitted count defaulting to 1)
        let f1 = &files[1];
        assert_eq!(f1.path, "src/lib.rs");
        assert_eq!(f1.old_path, None);
        assert_eq!(f1.status, DiffFileStatus::Modified);
        assert_eq!(f1.additions, 4);
        assert_eq!(f1.deletions, 2);
        assert_eq!(f1.hunks.len(), 2);
        assert_eq!(f1.hunks[0].id, "1:0");
        assert_eq!(f1.hunks[1].id, "1:1");
        assert_eq!(f1.hunks[1].old_start, 20);
        assert_eq!(f1.hunks[1].old_count, 1);
        assert_eq!(f1.hunks[1].new_start, 21);
        assert_eq!(f1.hunks[1].new_count, 2);

        // 2: Deleted file retains old path
        let f2 = &files[2];
        assert_eq!(f2.path, "src/obsolete.rs");
        assert_eq!(f2.old_path, None);
        assert_eq!(f2.status, DiffFileStatus::Deleted);
        assert_eq!(f2.additions, 0);
        assert_eq!(f2.deletions, 2);
        assert_eq!(f2.hunks.len(), 1);
        assert_eq!(f2.hunks[0].id, "2:0");

        // 3: Renamed file with edit
        let f3 = &files[3];
        assert_eq!(f3.path, "src/new_name.rs");
        assert_eq!(f3.old_path.as_deref(), Some("src/old_name.rs"));
        assert_eq!(f3.status, DiffFileStatus::Renamed);
        assert_eq!(f3.additions, 1);
        assert_eq!(f3.deletions, 1);
        assert_eq!(f3.hunks.len(), 1);
        assert_eq!(f3.hunks[0].id, "3:0");

        // 4: Binary file
        let f4 = &files[4];
        assert_eq!(f4.path, "assets/logo.png");
        assert_eq!(f4.old_path, None);
        assert_eq!(f4.status, DiffFileStatus::Binary);
        assert!(f4.hunks.is_empty());
    }

    #[test]
    fn tracks_hunk_line_numbers_meta_lines_and_dash_deletes() {
        let diff = "\
diff --git a/notes.md b/notes.md
index 1111111..2222222 100644
--- a/notes.md
+++ b/notes.md
@@ -10,4 +10,4 @@ section
 keep before
---- old horizontal rule
+--- new horizontal rule
 keep after
\\ No newline at end of file
";

        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        let hunk = &files[0].hunks[0];
        assert_eq!(hunk.header, "@@ -10,4 +10,4 @@ section");
        assert_eq!(hunk.lines.len(), 5);

        assert_eq!(
            hunk.lines[0],
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(10),
                new_line: Some(10),
                text: "keep before".to_owned(),
            }
        );
        assert_eq!(
            hunk.lines[1],
            DiffLine {
                kind: DiffLineKind::Delete,
                old_line: Some(11),
                new_line: None,
                text: "--- old horizontal rule".to_owned(),
            }
        );
        assert_eq!(
            hunk.lines[2],
            DiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(11),
                text: "--- new horizontal rule".to_owned(),
            }
        );
        assert_eq!(
            hunk.lines[3],
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(12),
                new_line: Some(12),
                text: "keep after".to_owned(),
            }
        );
        assert_eq!(
            hunk.lines[4],
            DiffLine {
                kind: DiffLineKind::Meta,
                old_line: None,
                new_line: None,
                text: "\\ No newline at end of file".to_owned(),
            }
        );
    }

    #[test]
    fn parses_plain_unified_diff_quoted_paths_and_git_binary_patch() {
        let diff = "\
--- \"a/dir with spaces/file \\\"one\\\".txt\"\t2026-01-01 00:00:00
+++ \"b/dir with spaces/file \\\"one\\\".txt\"\t2026-01-01 00:00:01
@@ -1 +1 @@
-alpha
+beta
--- a/second.txt
+++ b/second.txt
@@ -1 +1 @@
-one
+two
diff --git a/bin.dat b/bin.dat
index 1234567..89abcde 100644
GIT binary patch
literal 4
LcmZQzU|<5P00031

literal 0
HcmV?d00001

";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "dir with spaces/file \"one\".txt");
        assert_eq!(files[0].hunks[0].id, "0:0");
        assert_eq!(files[1].path, "second.txt");
        assert_eq!(files[1].hunks[0].id, "1:0");
        assert_eq!(files[2].path, "bin.dat");
        assert_eq!(files[2].status, DiffFileStatus::Binary);
        assert!(files[2].hunks.is_empty());
    }

    #[test]
    fn deterministic_hunk_ids_across_repeated_parses() {
        let diff = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1 +1 @@
-a
+b
@@ -10 +10 @@
-c
+d
";
        let first = parse_unified_diff(diff);
        let second = parse_unified_diff(diff);
        assert_eq!(first, second);
        assert_eq!(first[0].hunks[0].id, "0:0");
        assert_eq!(first[0].hunks[1].id, "0:1");
    }

    #[test]
    fn effective_hunk_decision_precedence_and_summary() {
        let diff = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1 +1 @@
-a1
+a2
@@ -10 +10 @@
-a3
+a4
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -1 +1 @@
-b1
+b2
";
        let files = parse_unified_diff(diff);
        let mut state = DiffReviewState::new("run-1");

        // Initially everything is pending.
        assert_eq!(
            effective_hunk_decision(&state, "a.rs", "0:0"),
            ReviewDecision::Pending
        );
        let initial = summarize_review(&files, &state);
        assert_eq!(
            initial,
            DiffReviewSummary {
                total_files: 2,
                total_hunks: 3,
                approved_hunks: 0,
                rejected_hunks: 0,
                pending_hunks: 3,
                ready_to_merge: false,
            }
        );

        // Approve file a.rs, override hunk 0:1 to Rejected, leave b.rs Pending.
        state
            .file_decisions
            .insert("a.rs".to_owned(), ReviewDecision::Approved);
        state
            .hunk_decisions
            .insert("0:1".to_owned(), ReviewDecision::Rejected);

        assert_eq!(
            effective_hunk_decision(&state, "a.rs", "0:0"),
            ReviewDecision::Approved
        );
        assert_eq!(
            effective_hunk_decision(&state, "a.rs", "0:1"),
            ReviewDecision::Rejected
        );
        assert_eq!(
            effective_hunk_decision(&state, "b.rs", "1:0"),
            ReviewDecision::Pending
        );

        let mid = summarize_review(&files, &state);
        assert_eq!(
            mid,
            DiffReviewSummary {
                total_files: 2,
                total_hunks: 3,
                approved_hunks: 1,
                rejected_hunks: 1,
                pending_hunks: 1,
                ready_to_merge: false,
            }
        );

        // Override hunk 0:1 explicitly back to Pending -> beats file Approved.
        state
            .hunk_decisions
            .insert("0:1".to_owned(), ReviewDecision::Pending);
        assert_eq!(
            effective_hunk_decision(&state, "a.rs", "0:1"),
            ReviewDecision::Pending
        );

        // Approve 0:1 and b.rs -> all hunks approved, ready_to_merge = true.
        state
            .hunk_decisions
            .insert("0:1".to_owned(), ReviewDecision::Approved);
        state
            .file_decisions
            .insert("b.rs".to_owned(), ReviewDecision::Approved);
        let done = summarize_review(&files, &state);
        assert_eq!(
            done,
            DiffReviewSummary {
                total_files: 2,
                total_hunks: 3,
                approved_hunks: 3,
                rejected_hunks: 0,
                pending_hunks: 0,
                ready_to_merge: true,
            }
        );
    }

    #[test]
    fn summarize_empty_and_hunkless_diffs() {
        let empty_state = DiffReviewState::new("run-empty");
        assert!(!summarize_review(&[], &empty_state).ready_to_merge);

        let rename_only = "\
diff --git a/old.txt b/new.txt
similarity index 100%
rename from old.txt
rename to new.txt
";
        let files = parse_unified_diff(rename_only);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status, DiffFileStatus::Renamed);
        assert!(files[0].hunks.is_empty());

        let mut state = DiffReviewState::new("run-rename");
        assert!(!summarize_review(&files, &state).ready_to_merge);
        state
            .file_decisions
            .insert("new.txt".to_owned(), ReviewDecision::Approved);
        assert!(summarize_review(&files, &state).ready_to_merge);
    }

    #[test]
    fn review_decision_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&ReviewDecision::Pending).unwrap(),
            "\"pending\""
        );
        assert_eq!(
            serde_json::to_string(&ReviewDecision::Approved).unwrap(),
            "\"approved\""
        );
        assert_eq!(
            serde_json::to_string(&ReviewDecision::Rejected).unwrap(),
            "\"rejected\""
        );
        assert_eq!(
            serde_json::from_str::<ReviewDecision>("\"approved\"").unwrap(),
            ReviewDecision::Approved
        );
    }

    #[test]
    fn persistence_round_trip_and_missing_default() {
        let dir = TempDir::new("persist");

        // Missing file loads default empty state.
        let initial = load_diff_review(dir.path(), "run_42-abc").expect("load default");
        assert_eq!(initial, DiffReviewState::new("run_42-abc"));

        let mut state = DiffReviewState::new("run_42-abc");
        state
            .file_decisions
            .insert("src/lib.rs".to_owned(), ReviewDecision::Approved);
        state
            .hunk_decisions
            .insert("0:1".to_owned(), ReviewDecision::Rejected);
        state
            .comments
            .insert("0:1".to_owned(), "Needs nil check".to_owned());
        state.updated_at_ms = 1_765_000_000_123;

        save_diff_review(dir.path(), &state).expect("save review state");

        let expected_path = dir.path().join("diff-reviews").join("run_42-abc.json");
        assert!(expected_path.is_file());

        // Ensure no leftover temp files remain.
        let leftover_temps = fs::read_dir(dir.path().join("diff-reviews"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftover_temps, 0);

        let loaded = load_diff_review(dir.path(), "run_42-abc").expect("load saved state");
        assert_eq!(loaded, state);
    }

    #[test]
    fn persistence_rejects_path_traversal_and_unsafe_run_ids() {
        let dir = TempDir::new("reject");
        let bad_ids = [
            "",
            ".",
            "..",
            "../secret",
            "a/b",
            "a\\b",
            "run.json",
            "run id",
            "run:1",
            "run\0id",
        ];

        for bad in bad_ids {
            let load_err = load_diff_review(dir.path(), bad).unwrap_err();
            assert_eq!(
                load_err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput on load for {bad:?}"
            );

            let state = DiffReviewState::new(bad);
            let save_err = save_diff_review(dir.path(), &state).unwrap_err();
            assert_eq!(
                save_err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput on save for {bad:?}"
            );
        }
    }

    #[test]
    fn load_rejects_corrupt_json() {
        let dir = TempDir::new("corrupt");
        let reviews_dir = dir.path().join("diff-reviews");
        fs::create_dir_all(&reviews_dir).unwrap();
        fs::write(reviews_dir.join("run-bad.json"), "{not valid json").unwrap();

        let err = load_diff_review(dir.path(), "run-bad").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn ignores_format_patch_footer_and_handles_mid_hunk_meta() {
        let diff = "\
diff --git a/eof.txt b/eof.txt
--- a/eof.txt
+++ b/eof.txt
@@ -1 +1 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
-- 
2.45.0
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        let hunk = &files[0].hunks[0];
        assert_eq!(hunk.deletions, 1);
        assert_eq!(hunk.additions, 1);
        assert_eq!(hunk.lines.len(), 4);
        assert_eq!(hunk.lines[0].kind, DiffLineKind::Delete);
        assert_eq!(hunk.lines[1].kind, DiffLineKind::Meta);
        assert_eq!(hunk.lines[2].kind, DiffLineKind::Add);
        assert_eq!(hunk.lines[3].kind, DiffLineKind::Meta);
    }
}
