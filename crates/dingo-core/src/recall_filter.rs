//! Project memory recall excludes handoffs and automated lessons by default.

use serde::{Deserialize, Serialize};

use crate::store::{MemoryEntry, MemoryKind};

/// Provenance class of a project-memory entry, used to rank recall results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceClass {
    /// Curated knowledge written for humans and future agents.
    Curated,
    /// Legacy serialized class. New handoffs are always automation noise.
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

/// Roles and tags do not determine whether an entry is curated.
pub fn classify_memory_entry(entry: &MemoryEntry) -> MemorySourceClass {
    if entry.kind == MemoryKind::Handoff || entry.source == "auto_lesson" {
        MemorySourceClass::AutomationNoise
    } else {
        MemorySourceClass::Curated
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
/// Pinned curated entries come first, followed by other curated entries and opted-in
/// automation. Within a tier the most recently updated entry comes first.
pub fn filter_memories_for_recall(
    entries: Vec<MemoryEntry>,
    opts: RecallFilterOptions,
) -> RecallFilterResult {
    let mut kept: Vec<(u8, MemoryEntry)> = Vec::with_capacity(entries.len());
    let mut hidden_automation_count = 0;

    for entry in entries {
        let class = classify_memory_entry(&entry);
        let keep = class == MemorySourceClass::Curated
            || opts.include_automation
            || (opts.include_failed_handoffs
                && entry.kind == MemoryKind::Handoff
                && entry.source != "auto_lesson"
                && entry
                    .tags
                    .iter()
                    .any(|tag| tag.trim().eq_ignore_ascii_case("status:failed")));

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
            bot_id: None,
            source: "human".to_owned(),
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
    fn all_handoffs_are_hidden_regardless_of_role_or_source() {
        for tags in [
            &[][..],
            &["role:orchestrator", "status:completed"],
            &["role:worker"],
        ] {
            let memory = entry(1, MemoryKind::Handoff, tags, false, 1);
            assert_eq!(
                classify_memory_entry(&memory),
                MemorySourceClass::AutomationNoise
            );
            assert!(
                filter_memories_for_recall(vec![memory], RecallFilterOptions::default())
                    .entries
                    .is_empty()
            );
        }
    }

    #[test]
    fn auto_lessons_require_automation_opt_in_even_when_pinned() {
        let mut lesson = entry(1, MemoryKind::Gotcha, &[], true, 1);
        lesson.source = "auto_lesson".to_owned();
        let hidden =
            filter_memories_for_recall(vec![lesson.clone()], RecallFilterOptions::default());
        assert!(hidden.entries.is_empty());
        assert_eq!(hidden.hidden_automation_count, 1);
        let shown = filter_memories_for_recall(
            vec![lesson],
            RecallFilterOptions {
                include_automation: true,
                ..Default::default()
            },
        );
        assert_eq!(ids(&shown), vec![1]);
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
            RecallFilterOptions {
                include_automation: true,
                ..Default::default()
            },
        );

        assert_eq!(ids(&result), vec![1, 2, 3]);
    }

    #[test]
    fn pinned_handoff_stays_below_unpinned_curated() {
        let curated = entry(1, MemoryKind::Decision, &[], false, 1);
        let pinned_handoff = entry(2, MemoryKind::Handoff, &["role:orchestrator"], true, 99);

        let result = filter_memories_for_recall(
            vec![pinned_handoff, curated],
            RecallFilterOptions {
                include_automation: true,
                ..Default::default()
            },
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

        let result = filter_memories_for_recall(
            entries,
            RecallFilterOptions {
                include_automation: true,
                ..Default::default()
            },
        );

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
