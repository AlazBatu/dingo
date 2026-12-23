//! Pure helpers for the interactive `/rewind` checkpoint picker.

use dingo_core::store::CheckpointRecord;

/// Compact relative age (`just now`, `5m ago`, `3h ago`, `2d ago`).
pub(crate) fn format_age(created_at_ms: i64, now_ms: i64) -> String {
    let secs = (now_ms - created_at_ms).max(0) / 1000;
    match secs {
        0..=59 => "just now".to_owned(),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// Chat lines for a checkpoint listing. `items` is newest first, so row `n` is exactly
/// the `steps` value that `/rewind n` restores.
pub(crate) fn checkpoint_lines(items: &[CheckpointRecord], now_ms: i64) -> Vec<String> {
    if items.is_empty() {
        return vec!["No checkpoints recorded for this session yet".to_owned()];
    }
    let mut lines = Vec::with_capacity(items.len() + 2);
    lines.push(format!(
        "Checkpoints ({}), newest first — state before each turn:",
        items.len()
    ));
    for (i, cp) in items.iter().enumerate() {
        let sha: String = cp.commit_sha.chars().take(8).collect();
        let note = match cp.problem {
            Some(_) => "  (file changes not recorded)",
            None => "",
        };
        lines.push(format!(
            "  {:>2}  turn {:<3} {:<9} {}  {sha}{note}",
            i + 1,
            cp.turn_seq,
            format_age(cp.created_at_ms, now_ms),
            cp.label
        ));
    }
    lines.push("Run /rewind <n> to restore one (asks for confirmation).".to_owned());
    lines
}

/// Warning shown while the user is asked to confirm a rewind.
pub(crate) fn confirm_text(session_label: &str, steps: usize) -> String {
    format!(
        " Rewind {session_label} to checkpoint {steps}? Puts back the files changed while those turns ran, your own edits in that time included, and starts a fresh provider session. If one of them was changed since, nothing happens. Press 'y' to confirm, any other key to cancel"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp(id: i64, turn: u32, label: &str, age_ms: i64) -> CheckpointRecord {
        CheckpointRecord {
            id,
            run_id: "r1".to_owned(),
            turn_seq: turn,
            ref_name: format!("refs/dingo/checkpoints/r1/{turn}"),
            commit_sha: "0123456789abcdef".to_owned(),
            label: label.to_owned(),
            created_at_ms: 1_000_000 - age_ms,
            exec_dir: None,
            end_sha: None,
            problem: None,
        }
    }

    #[test]
    fn formats_relative_ages() {
        assert_eq!(format_age(1_000, 1_000), "just now");
        assert_eq!(format_age(0, 59_000), "just now");
        assert_eq!(format_age(0, 5 * 60_000), "5m ago");
        assert_eq!(format_age(0, 3 * 3_600_000), "3h ago");
        assert_eq!(format_age(0, 2 * 86_400_000), "2d ago");
        // clock skew never yields a negative age
        assert_eq!(format_age(5_000, 1_000), "just now");
    }

    #[test]
    fn numbers_rows_newest_first_matching_steps() {
        let items = vec![cp(3, 3, "turn 3", 60_000), cp(2, 2, "turn 2", 3_600_000)];
        let lines = checkpoint_lines(&items, 1_000_000);
        assert!(lines[0].contains("Checkpoints (2)"));
        assert!(lines[1].trim_start().starts_with('1'));
        assert!(lines[1].contains("turn 3") && lines[1].contains("1m ago"));
        assert!(lines[1].ends_with("01234567"));
        assert!(lines[2].trim_start().starts_with('2'));
        assert!(lines[2].contains("1h ago"));
        assert!(lines.last().unwrap().contains("/rewind <n>"));
    }

    #[test]
    fn empty_listing_says_so() {
        let lines = checkpoint_lines(&[], 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("No checkpoints"));
    }

    #[test]
    fn confirm_text_says_what_is_put_back() {
        let text = confirm_text("abc123", 2);
        assert!(text.contains("checkpoint 2"));
        assert!(text.contains("your own edits in that time included"));
        assert!(text.contains("'y'"));
    }
}
