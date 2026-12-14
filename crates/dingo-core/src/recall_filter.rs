//! Recall-blindness filtering: keeps machine-generated automation noise out of project-memory
//! recall while preserving curated knowledge and meaningful interactive handoffs.

use serde::{Deserialize, Serialize};

use crate::store::{MemoryEntry, MemoryKind};

/// Provenance class of a project-memory entry, used to rank recall results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceClass {
    /// Curated knowledge written for humans and future agents.
    Curated,
    /// A meaningful handoff produced by an interactive session.
    InteractiveHandoff,
    /// Machine-generated run bookkeeping that stays out of recall by default.
    AutomationNoise,
}

/// Tuning knobs for [`filter_memories_for_recall`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallFilterOptions {
    /// Include every automation-noise entry, regardless of its tags.
    pub include_automation: bool,
    /// Include failed handoffs even when general automation noise stays hidden.
    pub include_failed_handoffs: bool,
    /// Maximum number of ranked entries to return. `0` disables truncation.
    pub limit: usize,
}

impl Default for RecallFilterOptions {
    fn default() -> Self {
        Self {
            include_automation: false,
            include_failed_handoffs: false,
            limit: 12,
        }
    }
}

/// Ranked recall payload plus the number of automation entries hidden by the filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallFilterResult {
    pub entries: Vec<MemoryEntry>,
    pub hidden_automation_count: usize,
}

/// Handoff tags that mark an entry as machine-generated automation noise.
const AUTOMATION_TAGS: &[&str] = &[
    "role:worker",
    "role:planner",
    "role:reviewer",
    "status:failed",
    "status:cancelled",
    "cron",
    "schedule",
    "kanban",
    "subagent",
    "compaction",
];

/// Handoff tags that mark an entry as a failed handoff.
const FAILED_HANDOFF_TAGS: &[&str] = &["status:failed"];

fn has_any_tag(entry: &MemoryEntry, patterns: &[&str]) -> bool {
    entry.tags.iter().any(|tag| {
        let tag = tag.trim();
        patterns
            .iter()
            .any(|pattern| tag.eq_ignore_ascii_case(pattern))
    })
}

fn is_failed_handoff(entry: &MemoryEntry) -> bool {
    entry.kind == MemoryKind::Handoff && has_any_tag(entry, FAILED_HANDOFF_TAGS)
}

/// Classifies an entry as curated, an interactive handoff, or automation noise.
///
/// Only handoffs can be automation noise: every other kind is durable curated knowledge.
/// A handoff is noise when any of its tags matches [`AUTOMATION_TAGS`].
pub fn classify_memory_entry(entry: &MemoryEntry) -> MemorySourceClass {
    match entry.kind {
        MemoryKind::Handoff => {
            if has_any_tag(entry, AUTOMATION_TAGS) {
                MemorySourceClass::AutomationNoise
            } else {
                MemorySourceClass::InteractiveHandoff
            }
        }
        MemoryKind::Observation
        | MemoryKind::Decision
        | MemoryKind::Gotcha
        | MemoryKind::Preference => MemorySourceClass::Curated,
    }
}

fn recall_tier(class: MemorySourceClass, pinned: bool) -> u8 {
    match class {
        MemorySourceClass::Curated if pinned => 0,
        MemorySourceClass::Curated => 1,
        MemorySourceClass::InteractiveHandoff => 2,
        MemorySourceClass::AutomationNoise => 3,
    }
}

/// Filters out automation noise, then ranks the remaining entries for recall.
///
/// Ranking order is pinned curated, curated, interactive handoffs, and finally automation noise
/// (only reachable when explicitly included). Each tier keeps newest-first by `updated_at_ms`,
/// falling back to newest `id` so the output is deterministic.
pub fn filter_memories_for_recall(
    entries: Vec<MemoryEntry>,
    opts: RecallFilterOptions,
) -> RecallFilterResult {
    let mut kept: Vec<(u8, MemoryEntry)> = Vec::with_capacity(entries.len());
    let mut hidden_automation_count = 0;

    for entry in entries {
        let class = classify_memory_entry(&entry);
        let keep = match class {
            MemorySourceClass::Curated | MemorySourceClass::InteractiveHandoff => true,
            MemorySourceClass::AutomationNoise => {
                opts.include_automation
                    || (opts.include_failed_handoffs && is_failed_handoff(&entry))
            }
        };

        if keep {
            kept.push((recall_tier(class, entry.pinned), entry));
        } else {
            hidden_automation_count += 1;
        }
    }

    kept.sort_by(|(tier_a, a), (tier_b, b)| {
        tier_a
            .cmp(tier_b)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            .then_with(|| b.id.cmp(&a.id))
    });

    let mut ranked: Vec<MemoryEntry> = kept.into_iter().map(|(_, entry)| entry).collect();
    if opts.limit > 0 {
        ranked.truncate(opts.limit);
    }

    RecallFilterResult {
        entries: ranked,
        hidden_automation_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(
        id: i64,
        kind: MemoryKind,
        tags: &[&str],
        pinned: bool,
        updated_at_ms: i64,
    ) -> MemoryEntry {
        MemoryEntry {
            id,
            project_root: PathBuf::from("/tmp/dingo-recall-project"),
            run_id: None,
            kind,
            title: format!("memory-{id}"),
            body: format!("body-{id}"),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            files: Vec::new(),
            pinned,
            created_at_ms: updated_at_ms,
            updated_at_ms,
        }
    }

    fn ids(result: &RecallFilterResult) -> Vec<i64> {
        result.entries.iter().map(|entry| entry.id).collect()
    }

    #[test]
    fn default_options_hide_automation_with_limit_twelve() {
        let opts = RecallFilterOptions::default();
        assert!(!opts.include_automation);
        assert!(!opts.include_failed_handoffs);
        assert_eq!(opts.limit, 12);
    }

    #[test]
    fn curated_kinds_are_curated_even_with_automation_tags() {
        for kind in [
            MemoryKind::Observation,
            MemoryKind::Decision,
            MemoryKind::Gotcha,
            MemoryKind::Preference,
        ] {
            let memory = entry(1, kind, &["role:worker", "status:failed"], false, 1);
            assert_eq!(
                classify_memory_entry(&memory),
                MemorySourceClass::Curated,
                "kind {kind:?} must stay curated"
            );
        }
    }

    #[test]
    fn completed_orchestrator_handoff_is_interactive() {
        let memory = entry(
            1,
            MemoryKind::Handoff,
            &["role:orchestrator", "status:completed"],
            false,
            1,
        );
        assert_eq!(
            classify_memory_entry(&memory),
            MemorySourceClass::InteractiveHandoff
        );
    }

    #[test]
    fn automation_tagged_handoffs_are_noise() {
        let cases: &[&[&str]] = &[
            &["role:worker"],
            &["role:planner"],
            &["role:reviewer"],
            &["status:failed"],
            &["status:cancelled"],
            &["cron"],
            &["schedule"],
            &["kanban"],
            &["subagent"],
            &["compaction"],
        ];

        for tags in cases {
            let memory = entry(1, MemoryKind::Handoff, tags, false, 1);
            assert_eq!(
                classify_memory_entry(&memory),
                MemorySourceClass::AutomationNoise,
                "tags {tags:?} must classify as automation noise"
            );
        }
    }

    #[test]
    fn automation_tag_matching_is_case_and_whitespace_insensitive() {
        let memory = entry(1, MemoryKind::Handoff, &["  ROLE:Worker "], false, 1);
        assert_eq!(
            classify_memory_entry(&memory),
            MemorySourceClass::AutomationNoise
        );
    }

    #[test]
    fn curated_decision_beats_failed_worker_handoff() {
        let curated = entry(1, MemoryKind::Decision, &[], false, 10);
        let failed_worker = entry(
            2,
            MemoryKind::Handoff,
            &["role:worker", "status:failed"],
            false,
            99,
        );

        let result = filter_memories_for_recall(
            vec![failed_worker, curated],
            RecallFilterOptions::default(),
        );

        assert_eq!(ids(&result), vec![1]);
        assert_eq!(result.hidden_automation_count, 1);
    }

    #[test]
    fn hidden_automation_count_reports_every_filtered_entry() {
        let entries = vec![
            entry(1, MemoryKind::Decision, &[], false, 1),
            entry(2, MemoryKind::Gotcha, &[], false, 2),
            entry(3, MemoryKind::Handoff, &["role:worker"], false, 3),
            entry(4, MemoryKind::Handoff, &["cron"], false, 4),
            entry(5, MemoryKind::Handoff, &["subagent"], false, 5),
        ];

        let result = filter_memories_for_recall(entries, RecallFilterOptions::default());

        assert_eq!(ids(&result), vec![2, 1]);
        assert_eq!(result.hidden_automation_count, 3);
    }

    #[test]
    fn include_automation_opt_in_keeps_noise_and_hides_nothing() {
        let entries = vec![
            entry(1, MemoryKind::Decision, &[], false, 10),
            entry(2, MemoryKind::Handoff, &["role:worker"], false, 20),
            entry(3, MemoryKind::Handoff, &["cron"], false, 30),
        ];

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: true,
                ..RecallFilterOptions::default()
            },
        );

        assert_eq!(ids(&result), vec![1, 3, 2]);
        assert_eq!(result.hidden_automation_count, 0);
    }

    #[test]
    fn include_failed_handoffs_keeps_only_failed_handoffs() {
        let entries = vec![
            entry(1, MemoryKind::Decision, &[], false, 10),
            entry(
                2,
                MemoryKind::Handoff,
                &["role:worker", "status:failed"],
                false,
                20,
            ),
            entry(3, MemoryKind::Handoff, &["cron"], false, 30),
        ];

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: false,
                include_failed_handoffs: true,
                limit: 12,
            },
        );

        assert_eq!(ids(&result), vec![1, 2]);
        assert_eq!(result.hidden_automation_count, 1);
    }

    #[test]
    fn cancelled_handoff_is_not_a_failed_handoff_opt_in() {
        let entries = vec![entry(
            1,
            MemoryKind::Handoff,
            &["role:worker", "status:cancelled"],
            false,
            10,
        )];

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: false,
                include_failed_handoffs: true,
                limit: 12,
            },
        );

        assert!(result.entries.is_empty());
        assert_eq!(result.hidden_automation_count, 1);
    }

    #[test]
    fn pinned_curated_memory_ranks_first_even_when_older() {
        let pinned_old = entry(1, MemoryKind::Preference, &[], true, 10);
        let fresh_curated = entry(2, MemoryKind::Decision, &[], false, 500);
        let handoff = entry(3, MemoryKind::Handoff, &["role:orchestrator"], false, 900);

        let result = filter_memories_for_recall(
            vec![handoff, fresh_curated, pinned_old],
            RecallFilterOptions::default(),
        );

        assert_eq!(ids(&result), vec![1, 2, 3]);
    }

    #[test]
    fn pinned_handoff_stays_below_unpinned_curated() {
        let curated = entry(1, MemoryKind::Decision, &[], false, 1);
        let pinned_handoff = entry(2, MemoryKind::Handoff, &["role:orchestrator"], true, 99);

        let result = filter_memories_for_recall(
            vec![pinned_handoff, curated],
            RecallFilterOptions::default(),
        );

        assert_eq!(ids(&result), vec![1, 2]);
    }

    #[test]
    fn tier_members_sort_newest_first() {
        let entries = vec![
            entry(1, MemoryKind::Decision, &[], false, 10),
            entry(2, MemoryKind::Gotcha, &[], false, 40),
            entry(3, MemoryKind::Handoff, &["role:orchestrator"], false, 20),
            entry(4, MemoryKind::Handoff, &["role:orchestrator"], false, 60),
        ];

        let result = filter_memories_for_recall(entries, RecallFilterOptions::default());

        assert_eq!(ids(&result), vec![2, 1, 4, 3]);
    }

    #[test]
    fn limit_truncates_ranked_entries_without_hiding_automation_count() {
        let entries = vec![
            entry(1, MemoryKind::Decision, &[], false, 10),
            entry(2, MemoryKind::Gotcha, &[], false, 20),
            entry(3, MemoryKind::Preference, &[], false, 30),
            entry(4, MemoryKind::Handoff, &["role:worker"], false, 40),
        ];

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: false,
                include_failed_handoffs: false,
                limit: 2,
            },
        );

        assert_eq!(ids(&result), vec![3, 2]);
        assert_eq!(result.hidden_automation_count, 1);
    }

    #[test]
    fn zero_limit_disables_truncation() {
        let entries = (1..=15)
            .map(|id| entry(id, MemoryKind::Decision, &[], false, id))
            .collect();

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: false,
                include_failed_handoffs: false,
                limit: 0,
            },
        );

        assert_eq!(result.entries.len(), 15);
        assert_eq!(result.entries[0].id, 15);
        assert_eq!(result.entries[14].id, 1);
    }

    #[test]
    fn empty_input_returns_empty_result() {
        let result = filter_memories_for_recall(Vec::new(), RecallFilterOptions::default());

        assert!(result.entries.is_empty());
        assert_eq!(result.hidden_automation_count, 0);
    }
}
