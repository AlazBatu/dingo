//! Privacy-safe per-message latency measurement keyed strictly by `message_id`.
//!
//! Traces record only opaque `message_id` strings, [`LatencyStage`] markers, and
//! millisecond timestamps. No message content, prompts, tool arguments, or secrets
//! are ever accepted or stored.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Default bounded capacity for [`LatencyTracker`].
pub const DEFAULT_MAX_ENTRIES: usize = 1024;

const STAGE_QUEUE_ACCEPT: &str = "queue_accept";
const STAGE_COMPACT: &str = "compact";
const STAGE_PERSIST: &str = "persist";
const STAGE_RENDER: &str = "render";

/// Ordered pipeline stages tracked for each message lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyStage {
    ClientSent,
    DaemonAccepted,
    CompactStarted,
    CompactFinished,
    EventPersisted,
    FirstVisible,
}

impl LatencyStage {
    /// All pipeline stages in canonical chronological order.
    pub const ALL: [LatencyStage; 6] = [
        LatencyStage::ClientSent,
        LatencyStage::DaemonAccepted,
        LatencyStage::CompactStarted,
        LatencyStage::CompactFinished,
        LatencyStage::EventPersisted,
        LatencyStage::FirstVisible,
    ];

    /// Stable snake_case label for this stage.
    pub fn as_str(self) -> &'static str {
        match self {
            LatencyStage::ClientSent => "client_sent",
            LatencyStage::DaemonAccepted => "daemon_accepted",
            LatencyStage::CompactStarted => "compact_started",
            LatencyStage::CompactFinished => "compact_finished",
            LatencyStage::EventPersisted => "event_persisted",
            LatencyStage::FirstVisible => "first_visible",
        }
    }
}

impl fmt::Display for LatencyStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Phase durations (in milliseconds) derived from a [`MessageLatencyTrace`].
///
/// Any phase whose bounding timestamps are missing or inverted (`end < start`) is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageDurations {
    pub queue_accept_ms: Option<u64>,
    pub compact_ms: Option<u64>,
    pub persist_ms: Option<u64>,
    pub render_ms: Option<u64>,
}

impl StageDurations {
    /// Returns the measured stage with the largest duration, breaking ties in pipeline order.
    pub fn dominant_stage(&self) -> Option<(&'static str, u64)> {
        [
            (STAGE_QUEUE_ACCEPT, self.queue_accept_ms),
            (STAGE_COMPACT, self.compact_ms),
            (STAGE_PERSIST, self.persist_ms),
            (STAGE_RENDER, self.render_ms),
        ]
        .into_iter()
        .filter_map(|(name, duration)| duration.map(|ms| (name, ms)))
        .reduce(|best, current| if current.1 > best.1 { current } else { best })
    }
}

/// Per-message timestamp trace keyed strictly by `message_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageLatencyTrace {
    pub message_id: String,
    pub stages: BTreeMap<LatencyStage, i64>,
}

impl MessageLatencyTrace {
    /// Creates an empty trace for `message_id`.
    pub fn new(message_id: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            stages: BTreeMap::new(),
        }
    }

    /// Records or updates the timestamp (in milliseconds) for `stage`.
    pub fn record_stage(&mut self, stage: LatencyStage, ts_ms: i64) {
        self.stages.insert(stage, ts_ms);
    }

    /// Returns the recorded timestamp for `stage`, if present.
    pub fn stage_timestamp(&self, stage: LatencyStage) -> Option<i64> {
        self.stages.get(&stage).copied()
    }

    /// Returns end-to-end latency from `ClientSent` to `FirstVisible`, if both are present
    /// and non-inverted.
    pub fn total_ms(&self) -> Option<u64> {
        elapsed_ms(
            self.stage_timestamp(LatencyStage::ClientSent),
            self.stage_timestamp(LatencyStage::FirstVisible),
        )
    }

    /// Computes per-phase durations (`queue_accept`, `compact`, `persist`, `render`).
    pub fn stage_durations_ms(&self) -> StageDurations {
        let client_sent = self.stage_timestamp(LatencyStage::ClientSent);
        let daemon_accepted = self.stage_timestamp(LatencyStage::DaemonAccepted);
        let compact_started = self.stage_timestamp(LatencyStage::CompactStarted);
        let compact_finished = self.stage_timestamp(LatencyStage::CompactFinished);
        let event_persisted = self.stage_timestamp(LatencyStage::EventPersisted);
        let first_visible = self.stage_timestamp(LatencyStage::FirstVisible);

        let queue_accept_ms = elapsed_ms(client_sent, daemon_accepted);
        let compact_ms = elapsed_ms(compact_started, compact_finished);

        // Only fall back to DaemonAccepted when compaction did not start; if CompactStarted was
        // recorded without CompactFinished, attributing the gap to persist would be misleading.
        let persist_start = match (compact_started, compact_finished) {
            (_, Some(finished)) => Some(finished),
            (Some(_), None) => None,
            (None, None) => daemon_accepted,
        };
        let persist_ms = elapsed_ms(persist_start, event_persisted);
        let render_ms = elapsed_ms(event_persisted, first_visible);

        StageDurations {
            queue_accept_ms,
            compact_ms,
            persist_ms,
            render_ms,
        }
    }

    /// Returns the stage with the largest measured duration for this message.
    pub fn dominant_stage(&self) -> Option<(&'static str, u64)> {
        self.stage_durations_ms().dominant_stage()
    }
}

fn elapsed_ms(start: Option<i64>, end: Option<i64>) -> Option<u64> {
    let delta = end?.checked_sub(start?)?;
    u64::try_from(delta).ok()
}

/// Aggregate bottleneck statistics for a single pipeline phase across traces.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageBottleneckStats {
    pub count: usize,
    pub total_ms: u64,
    pub avg_ms: u64,
    pub max_ms: u64,
    pub dominant_count: usize,
}

/// Aggregate bottleneck report across all traces retained in a [`LatencyTracker`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckSummary {
    pub trace_count: usize,
    pub complete_trace_count: usize,
    pub avg_total_ms: Option<u64>,
    pub max_total_ms: Option<u64>,
    pub dominant_stage: Option<String>,
    pub stages: BTreeMap<String, StageBottleneckStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TrackedEntry {
    seq: u64,
    trace: MessageLatencyTrace,
}

/// Bounded in-memory tracker correlating per-stage timestamps by `message_id`.
///
/// Evicts the least recently updated `message_id` when `max_entries` is reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyTracker {
    max_entries: usize,
    next_seq: u64,
    entries: HashMap<String, TrackedEntry>,
    recency_order: BTreeMap<u64, String>,
}

impl Default for LatencyTracker {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ENTRIES)
    }
}

impl LatencyTracker {
    /// Creates a new tracker retaining at most `max_entries` message traces.
    ///
    /// A `max_entries` of `0` disables retention (all inserts become no-ops).
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            next_seq: 0,
            entries: HashMap::new(),
            recency_order: BTreeMap::new(),
        }
    }

    /// Maximum number of message traces retained before eviction.
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Number of message traces currently retained.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no traces are currently retained.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears all retained traces.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.recency_order.clear();
    }

    /// Records `stage` at `ts_ms` for `message_id`, evicting the oldest trace if at capacity.
    pub fn record_stage(&mut self, message_id: impl Into<String>, stage: LatencyStage, ts_ms: i64) {
        if self.max_entries == 0 {
            return;
        }

        let key = message_id.into();
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;

        if let Some(entry) = self.entries.get_mut(&key) {
            self.recency_order.remove(&entry.seq);
            entry.seq = seq;
            entry.trace.record_stage(stage, ts_ms);
            self.recency_order.insert(seq, key);
            return;
        }

        while self.entries.len() >= self.max_entries {
            let Some((_, oldest_key)) = self.recency_order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_key);
        }

        let mut trace = MessageLatencyTrace::new(key.clone());
        trace.record_stage(stage, ts_ms);
        self.entries
            .insert(key.clone(), TrackedEntry { seq, trace });
        self.recency_order.insert(seq, key);
    }

    /// Looks up the trace for `message_id`, if still retained.
    pub fn get_trace(&self, message_id: &str) -> Option<&MessageLatencyTrace> {
        self.entries.get(message_id).map(|entry| &entry.trace)
    }

    /// Aggregates stage durations and identifies the dominant latency bottleneck across traces.
    pub fn summarize_bottlenecks(&self) -> BottleneckSummary {
        let mut summary = BottleneckSummary {
            trace_count: self.entries.len(),
            ..BottleneckSummary::default()
        };

        let mut total_sum: u128 = 0;
        let mut accumulators: [(&'static str, StageAccumulator); 4] = [
            (STAGE_QUEUE_ACCEPT, StageAccumulator::default()),
            (STAGE_COMPACT, StageAccumulator::default()),
            (STAGE_PERSIST, StageAccumulator::default()),
            (STAGE_RENDER, StageAccumulator::default()),
        ];

        for entry in self.entries.values() {
            let trace = &entry.trace;
            if let Some(total) = trace.total_ms() {
                summary.complete_trace_count += 1;
                total_sum += u128::from(total);
                summary.max_total_ms = summary.max_total_ms.max(Some(total));
            }

            let durations = trace.stage_durations_ms();
            let dominant = durations.dominant_stage().map(|(name, _)| name);
            let values = [
                durations.queue_accept_ms,
                durations.compact_ms,
                durations.persist_ms,
                durations.render_ms,
            ];

            for ((name, acc), duration) in accumulators.iter_mut().zip(values) {
                if let Some(ms) = duration {
                    acc.record(ms, dominant == Some(*name));
                }
            }
        }

        if summary.complete_trace_count > 0 {
            let avg = total_sum / (summary.complete_trace_count as u128);
            summary.avg_total_ms = Some(u64::try_from(avg).unwrap_or(u64::MAX));
        }

        let mut top_stage: Option<(&'static str, u64, usize)> = None;
        for (name, acc) in accumulators {
            if acc.count == 0 {
                continue;
            }
            let stats = acc.into_stats();
            let candidate = (name, stats.total_ms, stats.dominant_count);
            let replaces = match top_stage {
                None => true,
                Some((_, best_total, best_dom)) => {
                    (candidate.1, candidate.2) > (best_total, best_dom)
                }
            };
            if replaces {
                top_stage = Some(candidate);
            }
            summary.stages.insert(name.to_string(), stats);
        }

        summary.dominant_stage = top_stage.map(|(name, _, _)| name.to_string());
        summary
    }
}

#[derive(Default)]
struct StageAccumulator {
    count: usize,
    total_ms: u128,
    max_ms: u64,
    dominant_count: usize,
}

impl StageAccumulator {
    fn record(&mut self, duration_ms: u64, is_dominant: bool) {
        self.count += 1;
        self.total_ms += u128::from(duration_ms);
        self.max_ms = self.max_ms.max(duration_ms);
        if is_dominant {
            self.dominant_count += 1;
        }
    }

    fn into_stats(self) -> StageBottleneckStats {
        let total_ms = u64::try_from(self.total_ms).unwrap_or(u64::MAX);
        let avg_u128 = self.total_ms / (self.count as u128);
        let avg_ms = u64::try_from(avg_u128).unwrap_or(u64::MAX);
        StageBottleneckStats {
            count: self.count,
            total_ms,
            avg_ms,
            max_ms: self.max_ms,
            dominant_count: self.dominant_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correlates_full_lifecycle_by_message_id() {
        let mut tracker = LatencyTracker::new(16);

        tracker.record_stage("msg-1", LatencyStage::ClientSent, 1_000);
        tracker.record_stage("msg-2", LatencyStage::ClientSent, 1_005);
        tracker.record_stage("msg-1", LatencyStage::DaemonAccepted, 1_020);
        tracker.record_stage("msg-1", LatencyStage::CompactStarted, 1_025);
        tracker.record_stage("msg-2", LatencyStage::DaemonAccepted, 1_030);
        tracker.record_stage("msg-1", LatencyStage::CompactFinished, 1_125);
        tracker.record_stage("msg-1", LatencyStage::EventPersisted, 1_140);
        tracker.record_stage("msg-2", LatencyStage::EventPersisted, 1_060);
        tracker.record_stage("msg-1", LatencyStage::FirstVisible, 1_155);
        tracker.record_stage("msg-2", LatencyStage::FirstVisible, 1_070);

        let trace1 = tracker.get_trace("msg-1").expect("msg-1 trace exists");
        assert_eq!(trace1.total_ms(), Some(155));
        assert_eq!(
            trace1.stage_durations_ms(),
            StageDurations {
                queue_accept_ms: Some(20),
                compact_ms: Some(100),
                persist_ms: Some(15),
                render_ms: Some(15),
            }
        );
        assert_eq!(trace1.dominant_stage(), Some(("compact", 100)));

        let trace2 = tracker.get_trace("msg-2").expect("msg-2 trace exists");
        assert_eq!(trace2.total_ms(), Some(65));
        assert_eq!(
            trace2.stage_durations_ms(),
            StageDurations {
                queue_accept_ms: Some(25),
                compact_ms: None,
                persist_ms: Some(30),
                render_ms: Some(10),
            }
        );
        assert_eq!(trace2.dominant_stage(), Some(("persist", 30)));
    }

    #[test]
    fn detects_compaction_bottleneck_in_summary() {
        let mut tracker = LatencyTracker::new(16);

        for (id, base, compact_dur) in [("m1", 10_000, 900), ("m2", 20_000, 1_100)] {
            tracker.record_stage(id, LatencyStage::ClientSent, base);
            tracker.record_stage(id, LatencyStage::DaemonAccepted, base + 10);
            tracker.record_stage(id, LatencyStage::CompactStarted, base + 15);
            tracker.record_stage(id, LatencyStage::CompactFinished, base + 15 + compact_dur);
            tracker.record_stage(id, LatencyStage::EventPersisted, base + 30 + compact_dur);
            tracker.record_stage(id, LatencyStage::FirstVisible, base + 40 + compact_dur);
        }

        tracker.record_stage("m3", LatencyStage::ClientSent, 30_000);
        tracker.record_stage("m3", LatencyStage::DaemonAccepted, 30_008);
        tracker.record_stage("m3", LatencyStage::EventPersisted, 30_020);
        tracker.record_stage("m3", LatencyStage::FirstVisible, 30_025);

        let summary = tracker.summarize_bottlenecks();
        assert_eq!(summary.trace_count, 3);
        assert_eq!(summary.complete_trace_count, 3);
        assert_eq!(summary.dominant_stage.as_deref(), Some("compact"));
        assert_eq!(summary.max_total_ms, Some(1_140));
        assert_eq!(summary.avg_total_ms, Some(701));

        let compact = summary.stages.get("compact").expect("compact stats");
        assert_eq!(compact.count, 2);
        assert_eq!(compact.total_ms, 2_000);
        assert_eq!(compact.avg_ms, 1_000);
        assert_eq!(compact.max_ms, 1_100);
        assert_eq!(compact.dominant_count, 2);

        let persist = summary.stages.get("persist").expect("persist stats");
        assert_eq!(persist.count, 3);
        assert_eq!(persist.total_ms, 42);
        assert_eq!(persist.dominant_count, 1);
    }

    #[test]
    fn handles_missing_and_out_of_order_stages() {
        let mut out_of_order = MessageLatencyTrace::new("msg-ooo");
        out_of_order.record_stage(LatencyStage::FirstVisible, 5_300);
        out_of_order.record_stage(LatencyStage::EventPersisted, 5_260);
        out_of_order.record_stage(LatencyStage::DaemonAccepted, 5_040);
        out_of_order.record_stage(LatencyStage::ClientSent, 5_000);

        assert_eq!(out_of_order.total_ms(), Some(300));
        assert_eq!(
            out_of_order.stage_durations_ms(),
            StageDurations {
                queue_accept_ms: Some(40),
                compact_ms: None,
                persist_ms: Some(220),
                render_ms: Some(40),
            }
        );
        assert_eq!(out_of_order.dominant_stage(), Some(("persist", 220)));

        let mut incomplete = MessageLatencyTrace::new("msg-incomplete");
        incomplete.record_stage(LatencyStage::ClientSent, 1_000);
        incomplete.record_stage(LatencyStage::DaemonAccepted, 1_050);
        assert_eq!(incomplete.total_ms(), None);
        assert_eq!(
            incomplete.stage_durations_ms(),
            StageDurations {
                queue_accept_ms: Some(50),
                compact_ms: None,
                persist_ms: None,
                render_ms: None,
            }
        );
        assert_eq!(incomplete.dominant_stage(), Some(("queue_accept", 50)));

        // CompactStarted without CompactFinished suppresses persist attribution.
        let mut unclosed_compact = MessageLatencyTrace::new("msg-unclosed-compact");
        unclosed_compact.record_stage(LatencyStage::ClientSent, 1_000);
        unclosed_compact.record_stage(LatencyStage::DaemonAccepted, 1_010);
        unclosed_compact.record_stage(LatencyStage::CompactStarted, 1_020);
        unclosed_compact.record_stage(LatencyStage::EventPersisted, 1_500);
        unclosed_compact.record_stage(LatencyStage::FirstVisible, 1_520);
        assert_eq!(unclosed_compact.total_ms(), Some(520));
        assert_eq!(
            unclosed_compact.stage_durations_ms(),
            StageDurations {
                queue_accept_ms: Some(10),
                compact_ms: None,
                persist_ms: None,
                render_ms: Some(20),
            }
        );

        let mut skewed = MessageLatencyTrace::new("msg-skewed");
        skewed.record_stage(LatencyStage::ClientSent, 2_000);
        skewed.record_stage(LatencyStage::DaemonAccepted, 1_990);
        skewed.record_stage(LatencyStage::FirstVisible, 1_950);
        assert_eq!(skewed.total_ms(), None);
        assert_eq!(skewed.stage_durations_ms(), StageDurations::default());
        assert_eq!(skewed.dominant_stage(), None);
    }

    #[test]
    fn evicts_least_recently_updated_traces_at_capacity() {
        let mut tracker = LatencyTracker::new(2);
        tracker.record_stage("m1", LatencyStage::ClientSent, 100);
        tracker.record_stage("m2", LatencyStage::ClientSent, 200);
        assert_eq!(tracker.len(), 2);

        tracker.record_stage("m1", LatencyStage::DaemonAccepted, 110);
        tracker.record_stage("m3", LatencyStage::ClientSent, 300);

        assert_eq!(tracker.len(), 2);
        assert!(tracker.get_trace("m1").is_some());
        assert!(tracker.get_trace("m2").is_none());
        assert!(tracker.get_trace("m3").is_some());

        let mut zero_cap = LatencyTracker::new(0);
        zero_cap.record_stage("m1", LatencyStage::ClientSent, 100);
        assert!(zero_cap.is_empty());
        assert!(zero_cap.get_trace("m1").is_none());
    }

    #[test]
    fn serialized_json_is_privacy_safe_and_contains_no_message_body_fields() {
        let mut tracker = LatencyTracker::new(8);
        tracker.record_stage("msg-abc-123", LatencyStage::ClientSent, 1_000);
        tracker.record_stage("msg-abc-123", LatencyStage::DaemonAccepted, 1_015);
        tracker.record_stage("msg-abc-123", LatencyStage::CompactStarted, 1_020);
        tracker.record_stage("msg-abc-123", LatencyStage::CompactFinished, 1_120);
        tracker.record_stage("msg-abc-123", LatencyStage::EventPersisted, 1_130);
        tracker.record_stage("msg-abc-123", LatencyStage::FirstVisible, 1_140);

        let trace = tracker.get_trace("msg-abc-123").unwrap();
        let trace_value = serde_json::to_value(trace).expect("serialize trace");
        let trace_obj = trace_value.as_object().expect("trace is json object");
        let keys: Vec<&str> = trace_obj.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["message_id", "stages"]);

        let summary = tracker.summarize_bottlenecks();
        let summary_json = serde_json::to_string(&summary).expect("serialize summary");
        let tracker_json = serde_json::to_string(&tracker).expect("serialize tracker");
        let trace_json = serde_json::to_string(trace).expect("serialize trace string");

        let forbidden_fields = [
            "\"content\"",
            "\"body\"",
            "\"prompt\"",
            "\"text\"",
            "\"secret\"",
            "\"payload\"",
            "\"transcript\"",
            "\"message\"",
        ];
        for serialized in [&trace_json, &summary_json, &tracker_json] {
            for forbidden in forbidden_fields {
                assert!(
                    !serialized.contains(forbidden),
                    "serialized JSON unexpectedly contained {forbidden}: {serialized}"
                );
            }
        }

        let decoded_trace: MessageLatencyTrace =
            serde_json::from_str(&trace_json).expect("deserialize trace");
        assert_eq!(&decoded_trace, trace);
        assert_eq!(
            serde_json::to_string(&LatencyStage::CompactStarted).unwrap(),
            "\"compact_started\""
        );
    }
}
