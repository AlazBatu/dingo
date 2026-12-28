//! Tool output spill management and bounded wire-payload truncation.
//!
//! A single tool call can return megabytes of text. Sending that to a model, or broadcasting it
//! over the Unix socket, wastes context and bandwidth. This module keeps the invariant that an
//! agent-visible blob stays bounded while the complete output remains recoverable:
//!
//! * [`spill_tool_output`] leaves small output untouched. Large output is written in full to
//!   `<data_dir>/spills/<run_id>/<kind>_<call_id>.out` and replaced with a UTF-8-safe head plus
//!   tail, separated by a marker naming the spilled file and the number of hidden bytes.
//! * [`truncate_wire_payload`] bounds a socket broadcast the same way, with an explicit marker so
//!   a reader can tell the payload was cut rather than complete.
//! * [`gc_run_spills`] drops a finished run's spill directory and reports how many files went away.
//!
//! Every cut lands on a `char` boundary, so multibyte text (Turkish letters, emoji) never yields
//! invalid UTF-8 or a replacement character. No timestamp or random element appears in the
//! inline text, so the same input always produces the same [`SpillOutcome`].

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Inline budget used when a caller has no reason to pick its own limit.
pub const DEFAULT_INLINE_LIMIT_BYTES: usize = 16_384;
/// Upper bound for a single broadcast frame on the Unix socket.
pub const DEFAULT_WIRE_LIMIT_BYTES: usize = 65_536;

/// Directory under the data dir that holds per-run spill files.
const SPILLS_DIR: &str = "spills";
/// Longest accepted run/kind/call identifier, in bytes.
const MAX_IDENTIFIER_LEN: usize = 128;

/// Result of handing a tool output to [`spill_tool_output`].
///
/// `inline_text` is always safe to show to a model. `spilled_path` is `Some` exactly when the
/// full output was written to disk, and `truncated` mirrors that decision.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SpillOutcome {
    /// Text the caller should use in place of the original output.
    pub inline_text: String,
    /// Location of the complete output, when it was spilled.
    pub spilled_path: Option<PathBuf>,
    /// Byte length of the original, untruncated output.
    pub original_bytes: usize,
    /// Whether `inline_text` lost bytes relative to the original output.
    pub truncated: bool,
}

/// Returns `<data_dir>/spills/<run_id>` without touching the filesystem.
///
/// The directory is only created when something is spilled, so this stays a pure path
/// computation. `run_id` must be a bare identifier: empty strings, path separators, `.`/`..`
/// and anything outside ASCII `[A-Za-z0-9_-]` are rejected with [`io::ErrorKind::InvalidInput`].
pub fn spill_dir_for_run(data_dir: &Path, run_id: &str) -> io::Result<PathBuf> {
    let safe_id = validate_run_id(run_id)?;
    Ok(data_dir.join(SPILLS_DIR).join(safe_id))
}

/// Spills `content` to disk when it exceeds `inline_limit_bytes`.
///
/// Content at or under the limit is returned verbatim with no filesystem interaction. Larger
/// content is written atomically to
/// `<data_dir>/spills/<run_id>/<kind>_<call_id>.out`, and `inline_text` becomes the head and tail
/// of the output joined by a marker naming the spilled file.
///
/// `kind` and `call_id` are sanitized to `[A-Za-z0-9_-]`, so a caller-controlled identifier can
/// never escape the run's spill directory.
pub fn spill_tool_output(
    data_dir: &Path,
    run_id: &str,
    kind: &str,
    call_id: &str,
    content: &str,
    inline_limit_bytes: usize,
) -> io::Result<SpillOutcome> {
    let run_dir = spill_dir_for_run(data_dir, run_id)?;
    let safe_kind = sanitize_component(kind, "kind")?;
    let safe_call_id = sanitize_component(call_id, "call_id")?;

    let original_bytes = content.len();
    if original_bytes <= inline_limit_bytes {
        return Ok(SpillOutcome {
            inline_text: content.to_string(),
            spilled_path: None,
            original_bytes,
            truncated: false,
        });
    }

    let path = run_dir.join(format!("{safe_kind}_{safe_call_id}.out"));
    write_atomic(&path, content)?;

    let (head, tail) = split_head_tail(content, inline_limit_bytes);
    let hidden_bytes = original_bytes - head.len() - tail.len();
    let inline_text = format!(
        "{head}\n... [truncated {hidden_bytes} bytes; full output: {}] ...\n{tail}",
        path.display()
    );

    Ok(SpillOutcome {
        inline_text,
        spilled_path: Some(path),
        original_bytes,
        truncated: true,
    })
}

/// Deletes `<data_dir>/spills/<run_id>` and returns how many files it contained.
///
/// A missing directory yields `0` rather than an error, which keeps this safe to call from
/// cleanup paths that may run twice.
pub fn gc_run_spills(data_dir: &Path, run_id: &str) -> io::Result<usize> {
    let dir = spill_dir_for_run(data_dir, run_id)?;
    let metadata = match fs::symlink_metadata(&dir) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    if !metadata.is_dir() {
        fs::remove_file(&dir)?;
        return Ok(1);
    }

    let removed_files = count_files(&dir)?;
    fs::remove_dir_all(&dir)?;
    Ok(removed_files)
}

/// Bounds a payload for a Unix socket broadcast, keeping head and tail.
///
/// Returns the payload unchanged with `false` when it fits. Otherwise the result keeps at most
/// `max_bytes` of content split between head and tail, joined by a
/// `[wire truncated: showing N of M bytes]` marker, and the flag is `true`.
pub fn truncate_wire_payload(content: &str, max_bytes: usize) -> (String, bool) {
    let original_bytes = content.len();
    if original_bytes <= max_bytes {
        return (content.to_string(), false);
    }

    let (head, tail) = split_head_tail(content, max_bytes);
    let kept_bytes = head.len() + tail.len();
    let truncated =
        format!("{head}\n[wire truncated: showing {kept_bytes} of {original_bytes} bytes]\n{tail}");
    (truncated, true)
}

/// The same with no half word at the cut. In a private session the first half of a pseudonym can be
/// the one of somebody else.
pub(crate) fn truncate_between_words(content: &str, max_bytes: usize) -> String {
    if content.len() <= max_bytes {
        return content.to_owned();
    }
    let (head, tail) = split_head_tail(content, max_bytes);
    let head = without_half_a_word(head);
    let tail = tail.trim_start_matches(is_of_a_word);
    let (kept, all) = (head.len() + tail.len(), content.len());
    format!("{head}\n[wire truncated: showing {kept} of {all} bytes]\n{tail}")
}

/// `text` up to `end`, but no part of a number: `Kişi_01` of `Kişi_014` can be somebody else. Unlike
/// [`without_half_a_word`] it leaves the rest of a long word, so it also fits an ordinary session.
pub(crate) fn without_half_a_number(text: &str, end: usize) -> &str {
    let (head, rest) = text.split_at(end);
    match rest.starts_with(|c: char| c.is_ascii_digit()) {
        true => head.trim_end_matches(|c: char| c.is_ascii_digit()),
        false => head,
    }
}

/// The same for the first `max` characters.
pub(crate) fn first_chars(text: &str, max: usize) -> &str {
    let end = text.char_indices().nth(max).map(|(at, _)| at);
    without_half_a_number(text, end.unwrap_or(text.len()))
}

pub(crate) fn without_half_a_word(cut: &str) -> &str {
    cut.trim_end_matches(is_of_a_word)
}

fn is_of_a_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '\\')
}

/// Rejects anything that is not a bare `[A-Za-z0-9_-]` identifier.
fn validate_run_id(run_id: &str) -> io::Result<&str> {
    if run_id.is_empty() {
        return Err(invalid_input("run_id must not be empty".to_string()));
    }
    if run_id.len() > MAX_IDENTIFIER_LEN {
        return Err(invalid_input(format!(
            "run_id is {} bytes, limit is {MAX_IDENTIFIER_LEN}",
            run_id.len()
        )));
    }
    if !run_id.bytes().all(is_safe_byte) {
        return Err(invalid_input(format!(
            "invalid run_id '{run_id}': only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    Ok(run_id)
}

/// Maps an arbitrary identifier onto `[A-Za-z0-9_-]`.
///
/// One replacement `_` per disallowed character, so `../../x` becomes `______x` instead of a
/// traversal. Empty input is rejected because it cannot name a file.
fn sanitize_component(value: &str, field: &str) -> io::Result<String> {
    if value.is_empty() {
        return Err(invalid_input(format!("{field} must not be empty")));
    }
    let mut sanitized = String::with_capacity(value.len().min(MAX_IDENTIFIER_LEN));
    for ch in value.chars() {
        if sanitized.len() >= MAX_IDENTIFIER_LEN {
            break;
        }
        sanitized.push(if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            ch
        } else {
            '_'
        });
    }
    Ok(sanitized)
}

fn is_safe_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Splits `content` into a head and a tail whose combined length is at most `budget`.
///
/// Boundaries are moved inward so the result stays valid UTF-8, and the tail never overlaps the
/// head even for a budget smaller than one character.
pub(crate) fn split_head_tail(content: &str, budget: usize) -> (&str, &str) {
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let head_end = floor_char_boundary(content, head_budget);
    let tail_budget_start = ceil_char_boundary(content, content.len().saturating_sub(tail_budget));
    let tail_start = tail_budget_start.max(head_end);
    (&content[..head_end], &content[tail_start..])
}

fn floor_char_boundary(content: &str, index: usize) -> usize {
    let mut index = index.min(content.len());
    while index > 0 && !content.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(content: &str, index: usize) -> usize {
    let mut index = index.min(content.len());
    while !content.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn count_files(dir: &Path) -> io::Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            count += count_files(&entry.path())?;
        } else {
            count += 1;
        }
    }
    Ok(count)
}

fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        invalid_input(format!("path '{}' has no parent directory", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("spill");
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
                "dingo-output-spill-{label}-{}",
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

    fn repeated(unit: &str, wanted_bytes: usize) -> String {
        let mut out = String::with_capacity(wanted_bytes + unit.len());
        while out.len() < wanted_bytes {
            out.push_str(unit);
        }
        out
    }

    #[test]
    fn a_private_cut_leaves_no_half_word() {
        let text = format!("Kişi_014 {} Kişi_987", "x ".repeat(50));
        for max in 0..text.len() {
            let cut = truncate_between_words(&text, max);
            let words = cut.split_whitespace().filter(|word| word.contains("işi"));
            assert!(
                { words }.all(|word| word == "Kişi_014" || word == "Kişi_987"),
                "{cut}"
            );
            assert!(!cut.contains("_01 ") && !cut.contains("\n87"), "{cut}");
        }
        assert_eq!(truncate_between_words(&text, text.len()), text);
    }

    #[test]
    fn constants_match_the_shared_budgets() {
        assert_eq!(DEFAULT_INLINE_LIMIT_BYTES, 16_384);
        assert_eq!(DEFAULT_WIRE_LIMIT_BYTES, 65_536);
    }

    #[test]
    fn small_output_is_returned_without_spilling() {
        let temp = TempDir::new("small");
        let content = "cargo test: 42 passed; 0 failed";

        let outcome =
            spill_tool_output(temp.path(), "run-1", "bash", "call-1", content, 1024).unwrap();

        assert_eq!(outcome.inline_text, content);
        assert_eq!(outcome.spilled_path, None);
        assert_eq!(outcome.original_bytes, content.len());
        assert!(!outcome.truncated);
        assert!(
            !temp.path().join(SPILLS_DIR).exists(),
            "no spill directory should be created for inline output"
        );
    }

    #[test]
    fn output_exactly_at_the_limit_is_not_spilled() {
        let temp = TempDir::new("boundary");
        let content = repeated("x", 64);

        let outcome =
            spill_tool_output(temp.path(), "run-1", "bash", "call-1", &content, 64).unwrap();

        assert!(!outcome.truncated);
        assert_eq!(outcome.inline_text, content);
        assert_eq!(outcome.spilled_path, None);
    }

    #[test]
    fn large_output_spills_the_full_text_and_inlines_head_and_tail() {
        let temp = TempDir::new("large");
        let head_marker = "HEAD-SENTINEL-0123456789";
        let tail_marker = "TAIL-SENTINEL-9876543210";
        let middle = repeated("m", 4096);
        let content = format!("{head_marker}{middle}{tail_marker}");
        let limit = 256;

        let outcome =
            spill_tool_output(temp.path(), "run-1", "bash", "call-1", &content, limit).unwrap();

        assert!(outcome.truncated);
        assert_eq!(outcome.original_bytes, content.len());
        let path = outcome.spilled_path.expect("spilled path");
        assert_eq!(
            path,
            temp.path()
                .join(SPILLS_DIR)
                .join("run-1")
                .join("bash_call-1.out")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
        assert!(outcome.inline_text.starts_with(head_marker));
        assert!(outcome.inline_text.ends_with(tail_marker));

        let hidden_bytes = content.len() - limit;
        let marker = format!(
            "\n... [truncated {hidden_bytes} bytes; full output: {}] ...\n",
            path.display()
        );
        assert!(
            outcome.inline_text.contains(&marker),
            "inline text must carry the spill marker: {:?}",
            outcome.inline_text
        );
        let kept = outcome.inline_text.len() - marker.len();
        assert!(kept <= limit, "kept {kept} bytes, inline limit is {limit}");
    }

    #[test]
    fn repeated_runs_produce_identical_outcomes() {
        let temp = TempDir::new("determinism");
        let content = repeated("deterministic output line\n", 2048);

        let first =
            spill_tool_output(temp.path(), "run-1", "bash", "call-1", &content, 128).unwrap();
        let second =
            spill_tool_output(temp.path(), "run-1", "bash", "call-1", &content, 128).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn spill_is_utf8_safe_on_turkish_and_emoji_boundaries() {
        let temp = TempDir::new("utf8");
        let content = repeated("çğıöşü ÇĞİÖŞÜ ırmak 🚀🔥 çalışıyor\n", 2048);

        for limit in [0, 1, 2, 3, 5, 7, 8, 13, 21, 34, 55] {
            let outcome =
                spill_tool_output(temp.path(), "run-1", "bash", "call-1", &content, limit).unwrap();
            assert!(outcome.truncated, "limit {limit} should spill");
            let path = outcome.spilled_path.clone().expect("spilled path");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                content,
                "spilled file must keep every byte at limit {limit}"
            );
            assert!(
                !outcome.inline_text.contains('\u{FFFD}'),
                "limit {limit} produced a replacement character"
            );
            let (head, tail) = split_head_tail(&content, limit);
            assert!(head.len() + tail.len() <= limit);
            assert!(content.starts_with(head));
            assert!(content.ends_with(tail));
        }
    }

    #[test]
    fn spill_path_rejects_unsafe_run_ids() {
        let temp = TempDir::new("traversal");
        for run_id in ["", "../escape", "run/1", "run\\1", "run.1", "..", "çalışma"] {
            let err = spill_dir_for_run(temp.path(), run_id)
                .expect_err(&format!("run_id {run_id:?} must be rejected"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "run_id {run_id:?}");

            let err = spill_tool_output(temp.path(), run_id, "bash", "call-1", "short", 1024)
                .expect_err(&format!("spill must reject run_id {run_id:?}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "run_id {run_id:?}");

            let err = gc_run_spills(temp.path(), run_id)
                .expect_err(&format!("gc must reject run_id {run_id:?}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "run_id {run_id:?}");
        }
    }

    #[test]
    fn kind_and_call_id_are_sanitized_not_trusted() {
        let temp = TempDir::new("sanitize");
        let content = repeated("payload\n", 1024);

        let outcome =
            spill_tool_output(temp.path(), "run-1", "../../etc", "../passwd", &content, 64)
                .unwrap();

        let path = outcome.spilled_path.expect("spilled path");
        let spill_dir = temp.path().join(SPILLS_DIR).join("run-1");
        assert_eq!(path.parent(), Some(spill_dir.as_path()));
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("______etc____passwd.out")
        );
        assert!(fs::read_to_string(&path).unwrap().starts_with("payload"));
    }

    #[test]
    fn empty_kind_or_call_id_is_rejected() {
        let temp = TempDir::new("empty-parts");
        assert_eq!(
            spill_tool_output(temp.path(), "run-1", "", "call-1", "short", 1024)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            spill_tool_output(temp.path(), "run-1", "bash", "", "short", 1024)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn gc_run_spills_removes_the_run_directory_and_counts_files() {
        let temp = TempDir::new("gc");
        let content = repeated("output\n", 1024);
        for call_id in ["call-1", "call-2", "call-3"] {
            spill_tool_output(temp.path(), "run-1", "bash", call_id, &content, 64).unwrap();
        }
        spill_tool_output(temp.path(), "run-2", "bash", "call-1", &content, 64).unwrap();

        let spill_dir = temp.path().join(SPILLS_DIR).join("run-1");
        assert!(spill_dir.is_dir());

        assert_eq!(gc_run_spills(temp.path(), "run-1").unwrap(), 3);
        assert!(!spill_dir.exists());
        assert!(
            temp.path().join(SPILLS_DIR).join("run-2").is_dir(),
            "other runs must survive the sweep"
        );
        assert_eq!(gc_run_spills(temp.path(), "run-1").unwrap(), 0);
    }

    #[test]
    fn gc_run_spills_on_a_missing_run_returns_zero() {
        let temp = TempDir::new("gc-missing");
        assert_eq!(gc_run_spills(temp.path(), "never-ran").unwrap(), 0);
        assert!(!temp.path().join(SPILLS_DIR).exists());
    }

    #[test]
    fn wire_payload_under_the_limit_is_untouched() {
        let content = "{\"event\":\"tool_result\",\"bytes\":12}";
        let (payload, truncated) = truncate_wire_payload(content, content.len());
        assert_eq!(payload, content);
        assert!(!truncated);
    }

    #[test]
    fn wire_payload_over_the_limit_is_truncated_with_a_marker() {
        let head_marker = "WIRE-HEAD-1234567890";
        let tail_marker = "WIRE-TAIL-0987654321";
        let content = format!("{head_marker}{}{tail_marker}", repeated("w", 4096));
        let max_bytes = 300;

        let (payload, truncated) = truncate_wire_payload(&content, max_bytes);

        assert!(truncated);
        assert!(payload.starts_with(head_marker));
        assert!(payload.ends_with(tail_marker));
        let marker_prefix = "[wire truncated: showing ";
        assert!(payload.contains(marker_prefix), "payload: {payload}");
        let shown = payload
            .split(marker_prefix)
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .expect("shown byte count")
            .parse::<usize>()
            .expect("numeric byte count");
        let total = payload
            .split(" of ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .expect("total byte count")
            .parse::<usize>()
            .expect("numeric byte count");
        assert_eq!(total, content.len());
        assert!(
            shown <= max_bytes,
            "kept {shown} bytes over limit {max_bytes}"
        );
        assert!(shown > 0);
    }

    #[test]
    fn wire_truncation_never_splits_a_multibyte_character() {
        let content = repeated("şğıüöç 🚀🇹🇷 çalışma\n", 1024);
        for max_bytes in [1, 2, 4, 6, 9, 15, 16, 33, 64] {
            let (payload, truncated) = truncate_wire_payload(&content, max_bytes);
            assert!(truncated, "max_bytes {max_bytes} should truncate");
            assert!(
                !payload.contains('\u{FFFD}'),
                "max_bytes {max_bytes} produced a replacement character"
            );
            let marker = "[wire truncated: showing ";
            assert!(payload.contains(marker), "max_bytes {max_bytes}");
        }
    }

    #[test]
    fn wire_truncation_at_zero_bytes_keeps_only_the_marker() {
        let content = "some output";
        let (payload, truncated) = truncate_wire_payload(content, 0);
        assert!(truncated);
        assert!(payload.contains("[wire truncated: showing 0 of 11 bytes]"));
        assert!(!payload.contains("some output"));
    }

    #[test]
    fn spill_outcome_survives_a_json_round_trip() {
        let outcome = SpillOutcome {
            inline_text: "head\n... marker ...\ntail".to_string(),
            spilled_path: Some(PathBuf::from("/tmp/spills/run-1/bash_call-1.out")),
            original_bytes: 9_999,
            truncated: true,
        };

        let json = serde_json::to_string(&outcome).expect("serialize");
        let decoded: SpillOutcome = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(decoded, outcome);
    }
}
