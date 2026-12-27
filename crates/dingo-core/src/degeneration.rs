//! Degeneration guard: detects and truncates repetitive generation loops before they reach the
//! user or the event log.
//!
//! Two bounded detectors run over the tail of the output (at most the last 64 KiB):
//! a rolling-hash window detector for repeated 60-byte spans, and a distinct-line-ratio
//! detector for multi-line loops. Both are linear in the scanned region.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// Outputs shorter than this are never considered degenerate.
const MIN_TEXT_BYTES: usize = 300;
/// Maximum tail region scanned, so huge outputs stay bounded.
const MAX_SCAN_BYTES: usize = 64 * 1024;
/// Lines shorter than this are ignored by the line-ratio detector (avoids `}`/`},` noise).
const MIN_LINE_BYTES: usize = 8;
/// Minimum number of qualifying lines before the line-ratio detector may fire.
const MIN_LINE_COUNT: usize = 12;
/// Maximum distance a cut may move backwards to snap to a line start.
const LINE_SNAP_BYTES: usize = 200;

/// Tuning knobs for the degeneration guard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DegenerationConfig {
    /// Length of the repeated span probed by the window detector (default 60).
    pub window_chars: usize,
    /// Minimum number of occurrences of a span before it counts as a loop (default 5).
    pub min_repeats: usize,
    /// Minimum fraction of the tail covered by repetition before truncating (default 0.50).
    pub min_coverage: f64,
    /// Maximum distinct-line ratio for the multi-line loop detector (default 0.25).
    pub max_distinct_line_ratio: f64,
}

impl Default for DegenerationConfig {
    fn default() -> Self {
        Self {
            window_chars: 60,
            min_repeats: 5,
            min_coverage: 0.50,
            max_distinct_line_ratio: 0.25,
        }
    }
}

impl DegenerationConfig {
    fn normalized(self) -> Self {
        Self {
            window_chars: self.window_chars.clamp(8, 4096),
            min_repeats: self.min_repeats.max(2),
            min_coverage: self.min_coverage.clamp(0.0, 1.0),
            max_distinct_line_ratio: self.max_distinct_line_ratio.clamp(0.0, 1.0),
        }
    }
}

/// A detected repetition loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DegenerationHit {
    /// How many times the repeated span (or line) occurred.
    pub repeated_count: usize,
    /// Fraction of the tail after the cut that repetition covered, in `0.0..=1.0`.
    pub coverage: f64,
    /// Distinct non-empty lines divided by total non-empty lines in the scanned region.
    pub distinct_line_ratio: f64,
    /// Byte offset in the original text where the loop starts (UTF-8 boundary).
    pub cut_byte_offset: usize,
}

/// Detects a repetition loop in `text`, returning the measured hit without modifying the text.
pub fn detect_degeneration(text: &str, cfg: &DegenerationConfig) -> Option<DegenerationHit> {
    let cfg = cfg.normalized();
    if text.len() < MIN_TEXT_BYTES {
        return None;
    }

    let scan_start = floor_char_boundary(text, text.len().saturating_sub(MAX_SCAN_BYTES));
    let region = &text[scan_start..];
    let bytes = region.as_bytes();
    if bytes.len() < cfg.window_chars.saturating_mul(2) {
        return None;
    }

    let distinct_line_ratio = distinct_line_ratio(region);
    let window_hit = window_repetition(bytes, &cfg);
    let line_hit = line_repetition(region, &cfg);

    let mut best: Option<(usize, usize, f64)> = None;
    if let Some((cut, repeats, coverage)) = window_hit {
        // The line of dashes that a test runner prints is no loop.
        let repeated = coverage * (bytes.len() - cut) as f64;
        let long_enough = repeated >= MIN_TEXT_BYTES as f64;
        if repeats >= cfg.min_repeats && coverage >= cfg.min_coverage && long_enough {
            best = Some((cut, repeats, coverage));
        }
    }
    if let Some((cut, repeats, coverage)) = line_hit {
        match best {
            Some((best_cut, _, _)) if best_cut <= cut => {}
            _ => best = Some((cut, repeats, coverage)),
        }
    }

    let (cut, repeated_count, coverage) = best?;
    Some(DegenerationHit {
        repeated_count,
        coverage,
        distinct_line_ratio,
        cut_byte_offset: scan_start + cut,
    })
}

/// Truncates `text` before a detected repetition loop and appends a short placeholder.
///
/// The placeholder reports only counts and percentages; it never echoes any of the repeated
/// bytes. When no loop is detected the original text is returned unchanged.
pub fn truncate_degeneration(
    text: &str,
    cfg: &DegenerationConfig,
) -> (String, Option<DegenerationHit>) {
    let Some(hit) = detect_degeneration(text, cfg) else {
        return (text.to_owned(), None);
    };

    let cut = clean_cut(text, hit.cut_byte_offset);
    let mut out = String::with_capacity(cut + 128);
    out.push_str(&text[..cut]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "[output truncated: repetition loop detected (repeats={}, coverage={:.0}%)]",
        hit.repeated_count,
        hit.coverage * 100.0
    );
    (out, Some(hit))
}

fn clean_cut(text: &str, cut: usize) -> usize {
    let cut = floor_char_boundary(text, cut.min(text.len()));
    if let Some(newline) = text[..cut].rfind('\n') {
        let line_start = newline + 1;
        if cut - line_start <= LINE_SNAP_BYTES {
            return line_start;
        }
    }
    cut
}

/// Rolling-hash window detector. Returns `(cut_offset, max_repeats, coverage)` relative to `bytes`.
///
/// A candidate only counts as a loop when the region after its first occurrence is genuinely
/// periodic with the observed period, so template text that repeats a fixed phrase between
/// varying values does not trip the guard.
fn window_repetition(bytes: &[u8], cfg: &DegenerationConfig) -> Option<(usize, usize, f64)> {
    let window = cfg.window_chars.min(bytes.len() / 2);
    if window < 8 || bytes.len() < window * 2 {
        return None;
    }

    let hashes = rolling_hashes(bytes, window);

    #[derive(Clone, Copy)]
    struct Bucket {
        count: usize,
        first: usize,
        second: usize,
        last: usize,
    }

    let mut buckets: HashMap<u64, Bucket> = HashMap::with_capacity(hashes.len());
    for (pos, hash) in hashes.iter().enumerate() {
        buckets
            .entry(*hash)
            .and_modify(|bucket| {
                bucket.count += 1;
                if bucket.count == 2 {
                    bucket.second = pos;
                }
                bucket.last = pos;
            })
            .or_insert(Bucket {
                count: 1,
                first: pos,
                second: pos,
                last: pos,
            });
    }

    // Keep only buckets that recur at least `min_repeats` times, verified against real bytes so
    // hash collisions cannot fabricate loops.
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for bucket in buckets.values() {
        if bucket.count < cfg.min_repeats || bucket.second <= bucket.first {
            continue;
        }
        if bytes[bucket.first..bucket.first + window]
            != bytes[bucket.second..bucket.second + window]
        {
            continue;
        }
        if bytes[bucket.first..bucket.first + window] != bytes[bucket.last..bucket.last + window] {
            continue;
        }
        candidates.push((bucket.first, bucket.second - bucket.first));
    }
    candidates.sort_unstable();
    candidates.truncate(512);

    let total = bytes.len();
    for (first, period) in candidates {
        if period == 0 || first >= total {
            continue;
        }
        if first + period.saturating_mul(cfg.min_repeats) > total {
            continue;
        }

        // Extend the periodic run byte by byte. A true loop keeps `bytes[i] == bytes[i+period]`
        // across the whole repeated span; template text with varying values breaks almost at once.
        let limit = total.saturating_sub(period);
        let mut matched = 0usize;
        let mut index = first;
        while index < limit && bytes[index] == bytes[index + period] {
            matched += 1;
            index += 1;
        }

        let repeats = 1 + matched / period;
        if repeats < cfg.min_repeats {
            continue;
        }
        let span = period + matched;
        let denominator = total - first;
        if denominator == 0 {
            continue;
        }
        let coverage = span as f64 / denominator as f64;
        return Some((first, repeats, coverage));
    }

    None
}

fn rolling_hashes(bytes: &[u8], window: usize) -> Vec<u64> {
    const BASE: u64 = 0x0000_0100_0000_01b3;
    let mut out = Vec::with_capacity(bytes.len().saturating_sub(window) + 1);
    let mut hash = 0u64;
    let mut power = 1u64;
    for (index, byte) in bytes.iter().take(window).enumerate() {
        hash = hash.wrapping_mul(BASE).wrapping_add(*byte as u64 + 1);
        if index + 1 < window {
            power = power.wrapping_mul(BASE);
        }
    }
    out.push(hash);
    for index in window..bytes.len() {
        let outgoing = bytes[index - window] as u64 + 1;
        hash = hash.wrapping_sub(outgoing.wrapping_mul(power));
        hash = hash
            .wrapping_mul(BASE)
            .wrapping_add(bytes[index] as u64 + 1);
        out.push(hash);
    }
    out
}

/// Multi-line loop detector. Returns `(cut_offset, repeats, coverage)` relative to `region`.
fn line_repetition(region: &str, cfg: &DegenerationConfig) -> Option<(usize, usize, f64)> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for raw in region.split_inclusive('\n') {
        let trimmed = raw.trim();
        if trimmed.len() >= MIN_LINE_BYTES {
            lines.push((offset, trimmed.to_ascii_lowercase()));
        }
        offset += raw.len();
    }
    if lines.len() < MIN_LINE_COUNT {
        return None;
    }

    // (count, first_index) per distinct line.
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
    for (index, (_, text)) in lines.iter().enumerate() {
        counts
            .entry(text.as_str())
            .and_modify(|entry| entry.0 += 1)
            .or_insert((1, index));
    }
    let distinct = counts.len();
    let ratio = distinct as f64 / lines.len() as f64;
    if ratio > cfg.max_distinct_line_ratio {
        return None;
    }

    let mut cut: Option<(usize, usize)> = None;
    for (index, (start, text)) in lines.iter().enumerate() {
        let (count, first) = counts[text.as_str()];
        if count < cfg.min_repeats || first != index {
            continue;
        }
        match cut {
            Some((existing, _)) if existing <= *start => {}
            _ => cut = Some((*start, count)),
        }
    }
    let (cut_offset, repeats) = cut?;

    let repeated_lines = lines.len().saturating_sub(distinct);
    let coverage = repeated_lines as f64 / lines.len() as f64;
    Some((cut_offset, repeats, coverage))
}

fn distinct_line_ratio(region: &str) -> f64 {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut total = 0usize;
    for line in region.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        total += 1;
        seen.insert(trimmed);
    }
    if total == 0 {
        return 1.0;
    }
    seen.len() as f64 / total as f64
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_of_a_test_runner_is_no_loop() {
        let before = "I fixed the sum in calc.py and ran the tests of the project again. "
            .to_owned()
            + "They cover the two functions in it, and nothing else has changed since then. "
            + "The first one took the wrong sign, which made every result too small by far.";
        let report = format!(
            "{before}\n\ntest_add ... ok\n\n{}\nRan 1 test in 0.000s\n\nOK",
            "-".repeat(70)
        );
        assert!(report.len() > MIN_TEXT_BYTES);
        let config = DegenerationConfig::default();
        assert_eq!(
            truncate_degeneration(&report, &config),
            (report.clone(), None)
        );
        let stuck = format!("{before}\n{}", "-".repeat(4000));
        assert!(detect_degeneration(&stuck, &config).is_some());
    }

    fn repeated_unit() -> String {
        // 60 distinct printable ASCII bytes: no shorter internal period to confuse the detector.
        (0..60).map(|i| (b'!' + (i as u8 % 94)) as char).collect()
    }

    fn prose() -> String {
        let mut out = String::new();
        for i in 0..12 {
            out.push_str(&format!(
                "Step {i}: the watchdog checked module {i} and approved change {i}. "
            ));
        }
        out.push_str("Nothing here repeats verbatim, so the degeneration guard stays quiet.");
        out
    }

    #[test]
    fn large_real_sources_are_not_flagged() {
        for (name, source) in [
            ("engine.rs", include_str!("engine.rs")),
            ("tools.rs", include_str!("tools.rs")),
            ("store.rs", include_str!("store.rs")),
            ("memory.rs", include_str!("memory.rs")),
        ] {
            let hit = detect_degeneration(source, &DegenerationConfig::default());
            assert!(hit.is_none(), "{name} false positive: {hit:?}");
        }
    }

    #[test]
    fn default_config_matches_documented_thresholds() {
        let cfg = DegenerationConfig::default();
        assert_eq!(cfg.window_chars, 60);
        assert_eq!(cfg.min_repeats, 5);
        assert!((cfg.min_coverage - 0.50).abs() < f64::EPSILON);
        assert!((cfg.max_distinct_line_ratio - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn normal_prose_is_not_flagged() {
        let text = prose();
        assert!(text.len() > MIN_TEXT_BYTES);
        assert!(detect_degeneration(&text, &DegenerationConfig::default()).is_none());
        let (out, hit) = truncate_degeneration(&text, &DegenerationConfig::default());
        assert!(hit.is_none());
        assert_eq!(out, text);
    }

    #[test]
    fn normal_rust_source_is_not_flagged() {
        let source = include_str!("lib.rs");
        assert!(detect_degeneration(source, &DegenerationConfig::default()).is_none());
    }

    #[test]
    fn markdown_table_is_not_flagged() {
        let mut table =
            String::from("| id | name | status | owner |\n|----|------|--------|-------|\n");
        for row in 0..14 {
            table.push_str(&format!(
                "| {row} | service-{row} | status-{row} | team-{row} |\n"
            ));
        }
        assert!(detect_degeneration(&table, &DegenerationConfig::default()).is_none());
    }

    #[test]
    fn short_outputs_are_never_flagged() {
        let text = repeated_unit().repeat(4);
        assert!(text.len() < MIN_TEXT_BYTES);
        assert!(detect_degeneration(&text, &DegenerationConfig::default()).is_none());
    }

    #[test]
    fn exact_window_loop_six_times_is_truncated() {
        let prefix = "Here is the report:\n";
        let unit = repeated_unit();
        assert_eq!(unit.chars().count(), 60);
        let text = format!("{prefix}{}", unit.repeat(6));

        let hit = detect_degeneration(&text, &DegenerationConfig::default())
            .expect("60-char loop x6 must be detected");
        assert_eq!(hit.repeated_count, 6);
        assert!(hit.coverage >= 0.50);
        assert_eq!(hit.cut_byte_offset, prefix.len());

        let (out, hit) = truncate_degeneration(&text, &DegenerationConfig::default());
        let hit = hit.unwrap();
        assert_eq!(hit.repeated_count, 6);
        assert!(out.starts_with(prefix));
        assert!(out.contains("repetition loop detected"));
        assert!(out.contains("repeats=6"));
        assert!(!out.contains(&unit), "placeholder echoed looped bytes");
    }

    #[test]
    fn multi_line_loop_is_detected_and_truncated() {
        let line = "warning: retrying request after upstream timeout\n";
        let text = line.repeat(10);
        assert!(text.len() > MIN_TEXT_BYTES);

        let hit = detect_degeneration(&text, &DegenerationConfig::default()).unwrap();
        assert!(hit.repeated_count >= 5);
        assert!(hit.coverage >= 0.50);
        assert_eq!(hit.cut_byte_offset, 0);

        let (out, _) = truncate_degeneration(&text, &DegenerationConfig::default());
        assert!(!out.contains("upstream timeout"));
        assert!(out.contains("coverage=100%"));
    }

    #[test]
    fn utf8_multibyte_loop_cuts_on_char_boundary() {
        let prefix = "Aşağıdaki çıktı tekrar ediyor ve kesilmesi gerekiyor.\n";
        let unit = "şğüçöÖÜĞŞİ".repeat(2); // 20 chars / 40 bytes
        let text = format!("{prefix}{}", unit.repeat(12));
        assert!(text.len() > MIN_TEXT_BYTES);

        let (out, hit) = truncate_degeneration(&text, &DegenerationConfig::default());
        let hit = hit.expect("multibyte loop must be detected");
        assert!(text.is_char_boundary(hit.cut_byte_offset));
        assert!(out.starts_with(prefix));
        assert!(out.contains("repetition loop detected"));
        assert!(!out.contains(&unit));
    }

    #[test]
    fn placeholder_never_echoes_looped_bytes_and_reports_numbers() {
        let unit = "BLOWUP_BLOCK_".repeat(5); // 65 chars
        let text = format!("Lead-in text that is fine.\n{}", unit.repeat(6));
        let (out, hit) = truncate_degeneration(&text, &DegenerationConfig::default());
        let hit = hit.unwrap();

        assert!(out.contains(&format!("repeats={}", hit.repeated_count)));
        assert!(out.contains(&format!("coverage={:.0}%", hit.coverage * 100.0)));
        // Only the placeholder may remain after the prefix.
        let tail = &out["Lead-in text that is fine.".len()..];
        assert!(!tail.contains("BLOWUP_BLOCK"));
        assert!(tail.contains("output truncated"));
    }

    #[test]
    fn detect_and_truncate_report_consistent_offsets() {
        let text = format!("{}\n{}", prose(), repeated_unit().repeat(6));
        let cfg = DegenerationConfig::default();
        let hit = detect_degeneration(&text, &cfg).unwrap();
        let (out, trunc_hit) = truncate_degeneration(&text, &cfg);
        let trunc_hit = trunc_hit.unwrap();
        assert_eq!(hit.cut_byte_offset, trunc_hit.cut_byte_offset);
        assert!(out.len() < text.len());
        assert!(hit.distinct_line_ratio > 0.0);
    }

    #[test]
    fn spread_out_repeats_do_not_trigger() {
        // The same 60-byte window appears 6 times but never contiguously, so coverage stays low.
        let unit = repeated_unit();
        let mut text = String::new();
        let mut filler_index = 0usize;
        for _ in 0..6 {
            text.push_str(&unit);
            text.push('\n');
            for _ in 0..12 {
                text.push_str(&format!(
                    "Distinct filler sentence number {filler_index} keeps the document moving.\n"
                ));
                filler_index += 1;
            }
        }
        assert!(detect_degeneration(&text, &DegenerationConfig::default()).is_none());
    }
}
