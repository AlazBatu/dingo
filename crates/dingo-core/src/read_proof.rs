//! Read-proof edit gate: `edit` may only modify content the agent has already
//! observed (via `read`) or produced (via `write`) in the same session.
//!
//! The gate catches three failure modes:
//! * editing a file that was never read (`Unread`),
//! * editing against content that changed on disk after the read (`Stale`),
//! * editing lines outside the slice the agent actually saw (`OutOfRange`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::trust::sha256_hex;

/// SHA-256 digest of the exact content bytes the agent last observed.
pub type ContentHash = [u8; 32];

/// Proof that `path` was read (or fully written) with `content_hash` at `read_at_ms`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    pub path: PathBuf,
    pub content_hash: ContentHash,
    /// 1-based inclusive line ranges the agent has actually seen.
    pub ranges: Vec<(usize, usize)>,
    pub read_at_ms: i64,
}

impl ReadRecord {
    /// Returns `true` when `span` (1-based, inclusive) is fully covered by a recorded range.
    pub fn covers(&self, span: (usize, usize)) -> bool {
        self.ranges
            .iter()
            .any(|&(start, end)| start <= span.0 && span.1 <= end)
    }
}

/// Outcome of checking an edit against the recorded read proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditVerdict {
    /// The edit target was read and is still current.
    Ok,
    /// No read/write proof exists for the path.
    Unread,
    /// The on-disk content no longer matches the content that was read.
    /// `expected_hash` is the hash recorded at read time; `actual_hash` is the
    /// hash of the file right now.
    Stale {
        expected_hash: String,
        actual_hash: String,
    },
    /// The matched lines fall outside the ranges that were previously read.
    OutOfRange {
        requested_line: usize,
        read_ranges: Vec<(usize, usize)>,
    },
}

impl EditVerdict {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    /// Renders an actionable error message; empty for [`EditVerdict::Ok`].
    pub fn message(&self, display_path: &str) -> String {
        match self {
            Self::Ok => String::new(),
            Self::Unread => format!(
                "{display_path} must be read before editing; call read on {display_path} first"
            ),
            Self::Stale {
                expected_hash,
                actual_hash,
            } => format!(
                "file {display_path} was modified on disk since last read; re-read {display_path} \
                 before editing (expected sha256 {expected_hash}, found {actual_hash})"
            ),
            Self::OutOfRange {
                requested_line,
                read_ranges,
            } => format!(
                "edit target line {requested_line} is outside previously read ranges [{}] in \
                 {display_path}; read those lines first",
                format_ranges(read_ranges)
            ),
        }
    }
}

/// SHA-256 digest of `bytes` as raw bytes.
pub fn sha256_of(bytes: &[u8]) -> ContentHash {
    let hex = sha256_hex(bytes);
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let hi = hex_value(pair[0]);
        let lo = hex_value(pair[1]);
        *slot = (hi << 4) | lo;
    }
    out
}

/// Lowercase hex rendering of a [`ContentHash`].
pub fn hash_hex(hash: &ContentHash) -> String {
    let mut out = String::with_capacity(64);
    for byte in hash {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

/// Line count using the same `lines()` semantics as the `read` tool; at least 1.
pub fn line_count(content: &str) -> usize {
    content.lines().count().max(1)
}

/// 1-based line number containing `offset` (byte offset into `content`).
pub fn line_of_offset(content: &str, offset: usize) -> usize {
    let clamped = offset.min(content.len());
    content.as_bytes()[..clamped]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1
}

/// 1-based inclusive line spans covered by each match of `needle` in `content`.
///
/// `replace_all == false` inspects only the first match because `edit` then
/// requires a unique match anyway.
pub fn line_ranges_for_matches(
    content: &str,
    needle: &str,
    replace_all: bool,
) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut search_from = 0usize;
    while let Some(relative) = content[search_from..].find(needle) {
        let start = search_from + relative;
        let end = start + needle.len();
        spans.push((
            line_of_offset(content, start),
            line_of_offset(content, end.saturating_sub(1)),
        ));
        if !replace_all || end >= content.len() {
            break;
        }
        search_from = end;
    }
    spans
}

/// Checks the current content hash and matched line spans against a recorded read.
pub fn verify_edit_read_proof(
    record: Option<&ReadRecord>,
    current_hash: ContentHash,
    match_spans: &[(usize, usize)],
) -> EditVerdict {
    let Some(record) = record else {
        return EditVerdict::Unread;
    };
    if record.content_hash != current_hash {
        return EditVerdict::Stale {
            expected_hash: hash_hex(&record.content_hash),
            actual_hash: hash_hex(&current_hash),
        };
    }
    if let Some((requested_line, _)) = match_spans.iter().find(|span| !record.covers(**span)) {
        return EditVerdict::OutOfRange {
            requested_line: *requested_line,
            read_ranges: record.ranges.clone(),
        };
    }
    EditVerdict::Ok
}

/// Session-scoped store of [`ReadRecord`]s keyed by canonical file path.
#[derive(Debug)]
pub struct ReadProofTracker {
    enforce: AtomicBool,
    records: Mutex<HashMap<PathBuf, ReadRecord>>,
}

impl ReadProofTracker {
    pub fn new(enforce: bool) -> Self {
        Self {
            enforce: AtomicBool::new(enforce),
            records: Mutex::new(HashMap::new()),
        }
    }

    /// Production default: the gate is on.
    pub fn production() -> Self {
        Self::new(true)
    }

    pub fn enforcement_enabled(&self) -> bool {
        self.enforce.load(Ordering::Relaxed)
    }

    pub fn set_enforcement(&self, enabled: bool) {
        self.enforce.store(enabled, Ordering::Relaxed);
    }

    /// Records that `path` was observed with `content_hash` over `ranges`.
    pub fn record(&self, path: &Path, content_hash: ContentHash, ranges: Vec<(usize, usize)>) {
        let record = ReadRecord {
            path: path.to_path_buf(),
            content_hash,
            ranges: merge_ranges(ranges),
            read_at_ms: now_ms(),
        };
        self.lock_records().insert(path.to_path_buf(), record);
    }

    /// Records a full-file read/write (`(1, total_lines)`).
    pub fn record_full_file(&self, path: &Path, content_hash: ContentHash, total_lines: usize) {
        self.record(path, content_hash, vec![(1, total_lines.max(1))]);
    }

    pub fn record_for(&self, path: &Path) -> Option<ReadRecord> {
        self.lock_records().get(path).cloned()
    }

    pub fn clear(&self, path: &Path) {
        self.lock_records().remove(path);
    }

    /// Evaluates an edit against the recorded proof and current content hash.
    pub fn evaluate(
        &self,
        path: &Path,
        current_hash: ContentHash,
        match_spans: &[(usize, usize)],
    ) -> EditVerdict {
        if !self.enforcement_enabled() {
            return EditVerdict::Ok;
        }
        let record = self.record_for(path);
        verify_edit_read_proof(record.as_ref(), current_hash, match_spans)
    }

    fn lock_records(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, ReadRecord>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Build-artifact directories whose files are generated, so the gate adds no
/// value there. Mirrors `IGNORED_DIRS` in `tools.rs`.
const EXEMPT_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
];

/// Returns `true` for generated or vendored paths that `edit` may touch without
/// a read proof (their content is reproducible from source).
pub fn is_generated_or_exempt(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| EXEMPT_DIRS.contains(&name))
    })
}

fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|&(start, end)| start >= 1 && start <= end);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some((_, previous_end)) if start <= previous_end.saturating_add(1) => {
                *previous_end = (*previous_end).max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn format_ranges(ranges: &[(usize, usize)]) -> String {
    if ranges.is_empty() {
        return "none".to_owned();
    }
    ranges
        .iter()
        .map(|(start, end)| format!("{start}-{end}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(ranges: &[(usize, usize)], content: &str) -> ReadRecord {
        ReadRecord {
            path: PathBuf::from("sample.txt"),
            content_hash: sha256_of(content.as_bytes()),
            ranges: ranges.to_vec(),
            read_at_ms: 0,
        }
    }

    #[test]
    fn read_proof_sha256_matches_fips_vector() {
        let hash = sha256_of(b"abc");
        assert_eq!(
            hash_hex(&hash),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[test]
    fn read_proof_line_ranges_span_multiline_matches() {
        let content = "alpha\nbeta\ngamma\nalpha\n";
        assert_eq!(
            line_ranges_for_matches(content, "beta\ngamma", false),
            vec![(2, 3)]
        );
        assert_eq!(
            line_ranges_for_matches(content, "alpha", true),
            vec![(1, 1), (4, 4)]
        );
        assert_eq!(line_ranges_for_matches(content, "absent", true), vec![]);
    }

    #[test]
    fn read_proof_verdict_unread_when_no_record() {
        assert_eq!(
            verify_edit_read_proof(None, sha256_of(b"x"), &[(1, 1)]),
            EditVerdict::Unread
        );
    }

    #[test]
    fn read_proof_verdict_stale_carries_hashes() {
        let content = "alpha\n";
        let record = record(&[(1, 1)], content);
        let verdict = verify_edit_read_proof(Some(&record), sha256_of(b"alphabet\n"), &[(1, 1)]);
        match verdict {
            EditVerdict::Stale {
                expected_hash,
                actual_hash,
            } => {
                assert_eq!(expected_hash, hash_hex(&sha256_of(content.as_bytes())));
                assert_eq!(actual_hash, hash_hex(&sha256_of(b"alphabet\n")));
            }
            other => panic!("expected stale verdict, got {other:?}"),
        }
    }

    #[test]
    fn read_proof_verdict_out_of_range_and_ok() {
        let content = "one\ntwo\nthree\n";
        let record = record(&[(1, 2)], content);
        let hash = record.content_hash;
        assert_eq!(
            verify_edit_read_proof(Some(&record), hash, &[(3, 3)]),
            EditVerdict::OutOfRange {
                requested_line: 3,
                read_ranges: vec![(1, 2)],
            }
        );
        assert_eq!(
            verify_edit_read_proof(Some(&record), hash, &[(1, 1), (2, 2)]),
            EditVerdict::Ok
        );
    }

    #[test]
    fn read_proof_tracker_merges_ranges_and_round_trips_records() {
        let tracker = ReadProofTracker::production();
        let path = Path::new("/tmp/read_proof_sample.rs");
        tracker.record(path, sha256_of(b"a\nb\nc\n"), vec![(3, 3), (1, 2)]);
        let record = tracker.record_for(path).expect("record");
        assert_eq!(record.ranges, vec![(1, 3)]);
        tracker.clear(path);
        assert!(tracker.record_for(path).is_none());
    }

    #[test]
    fn read_proof_tracker_can_be_disabled() {
        let tracker = ReadProofTracker::new(false);
        assert!(!tracker.enforcement_enabled());
        assert_eq!(
            tracker.evaluate(Path::new("x"), sha256_of(b"x"), &[(1, 1)]),
            EditVerdict::Ok
        );
        tracker.set_enforcement(true);
        assert_eq!(
            tracker.evaluate(Path::new("x"), sha256_of(b"x"), &[(1, 1)]),
            EditVerdict::Unread
        );
    }

    #[test]
    fn read_proof_exempts_generated_dirs_only() {
        assert!(is_generated_or_exempt(Path::new(
            "/repo/target/debug/build.rs"
        )));
        assert!(is_generated_or_exempt(Path::new(
            "/repo/node_modules/pkg/index.js"
        )));
        assert!(!is_generated_or_exempt(Path::new("/repo/src/build.rs")));
        assert!(!is_generated_or_exempt(Path::new("/repo/src/lib.rs")));
    }

    #[test]
    fn read_proof_messages_are_actionable() {
        let unread = EditVerdict::Unread.message("src/lib.rs");
        assert!(unread.contains("must be read before editing"));
        assert!(unread.contains("call read on src/lib.rs first"));

        let stale = EditVerdict::Stale {
            expected_hash: "aa".to_owned(),
            actual_hash: "bb".to_owned(),
        }
        .message("src/lib.rs");
        assert!(stale.contains("modified on disk since last read"));
        assert!(stale.contains("re-read src/lib.rs before editing"));

        let out_of_range = EditVerdict::OutOfRange {
            requested_line: 9,
            read_ranges: vec![(1, 2)],
        }
        .message("src/lib.rs");
        assert!(out_of_range.contains("outside previously read ranges [1-2]"));
        assert!(out_of_range.contains("read those lines first"));
    }
}
