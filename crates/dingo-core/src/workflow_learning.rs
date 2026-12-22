//! Workflow learning: mine repeated successful session traces into reviewable drafts.
//!
//! A draft is inert until a human approves it. Approval produces a [`WorkflowSpec`]
//! that passes [`validate_workflow`] and can be persisted with the existing workflow
//! versioning surface (`save_workflow`, `revert_workflow`), so learned workflows take
//! part in the same revision and rollback history as hand-written ones.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::workflows::{render_step_prompt, validate_workflow, WorkflowSpec, WorkflowStep};

/// One step observed inside a recorded session trace (`depends_on` holds zero-based indices).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedStep {
    pub role: String,
    pub task_hint: String,
    #[serde(default)]
    pub depends_on: Vec<usize>,
    #[serde(default)]
    pub isolated: bool,
}

/// A single recorded run that may contribute to a learned workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTrace {
    pub run_id: String,
    pub task: String,
    pub succeeded: bool,
    #[serde(default)]
    pub steps: Vec<ObservedStep>,
}

/// Review state of a learned workflow draft.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftDecision {
    #[default]
    Pending,
    Approved,
    Rejected,
}

/// A candidate workflow mined from repeated successful traces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedWorkflowDraft {
    pub fingerprint: String,
    pub workflow_name: String,
    pub description: String,
    pub steps: Vec<ObservedStep>,
    pub source_run_ids: Vec<String>,
    pub occurrences: usize,
    pub decision: DraftDecision,
}

/// One fully resolved step inside a dry-run preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedStep {
    pub id: String,
    pub role: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
    pub isolated: bool,
}

/// Non-executing preview of a draft against a sample task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunPreview {
    pub workflow_name: String,
    pub sample_task: String,
    pub waves: Vec<Vec<String>>,
    pub resolved_steps: Vec<ResolvedStep>,
}

/// Mines repeated successful multi-step role sequences into pending drafts.
///
/// Traces that failed, or that contain fewer than two steps, are ignored.
/// `rejected_fingerprints` suppresses patterns a human already turned down.
/// `min_occurrences` is clamped to at least one. Results are ordered by
/// occurrence count (descending) and then fingerprint, so the output is stable.
pub fn detect_repeated_workflows(
    traces: &[SessionTrace],
    rejected_fingerprints: &[String],
    min_occurrences: usize,
) -> Vec<LearnedWorkflowDraft> {
    let threshold = min_occurrences.max(1);
    let rejected: HashSet<&str> = rejected_fingerprints.iter().map(String::as_str).collect();
    let mut groups: BTreeMap<String, Vec<&SessionTrace>> = BTreeMap::new();

    for trace in traces {
        if !trace.succeeded || trace.steps.len() < 2 {
            continue;
        }
        let fingerprint = fingerprint_steps(&trace.steps);
        if rejected.contains(fingerprint.as_str()) {
            continue;
        }
        groups.entry(fingerprint).or_default().push(trace);
    }

    let mut drafts: Vec<LearnedWorkflowDraft> = groups
        .into_iter()
        .filter(|(_, runs)| runs.len() >= threshold)
        .map(|(fingerprint, runs)| build_draft(fingerprint, &runs))
        .collect();

    drafts.sort_by(|left, right| {
        right
            .occurrences
            .cmp(&left.occurrences)
            .then_with(|| left.fingerprint.cmp(&right.fingerprint))
    });
    drafts
}

/// Expands `{task}` placeholders and computes execution waves without executing anything.
pub fn preview_learned_workflow(draft: &LearnedWorkflowDraft, sample_task: &str) -> DryRunPreview {
    let ids = assign_step_ids(&draft.steps);

    let waves = wave_indices(&draft.steps)
        .into_iter()
        .map(|wave| wave.into_iter().map(|index| ids[index].clone()).collect())
        .collect();

    let resolved_steps = draft
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| ResolvedStep {
            id: ids[index].clone(),
            role: sanitized_role(&step.role),
            prompt: render_step_prompt(&prompt_template(&step.task_hint), sample_task, &[]),
            depends_on: resolve_depends_on(step, index, &ids),
            isolated: step.isolated,
        })
        .collect();

    DryRunPreview {
        workflow_name: draft.workflow_name.clone(),
        sample_task: sample_task.to_owned(),
        waves,
        resolved_steps,
    }
}

/// Converts a pending draft into a validated [`WorkflowSpec`].
///
/// Rejected drafts cannot be approved; create a fresh draft instead.
pub fn approve_learned_workflow(draft: &mut LearnedWorkflowDraft) -> Result<WorkflowSpec, String> {
    if draft.decision == DraftDecision::Rejected {
        return Err(format!(
            "draft '{}' was rejected; create a new draft before approving",
            draft.workflow_name
        ));
    }

    let spec = build_spec(draft);
    validate_workflow(&spec).map_err(|err| {
        format!(
            "learned workflow '{}' is invalid: {err}",
            draft.workflow_name
        )
    })?;
    draft.decision = DraftDecision::Approved;
    Ok(spec)
}

/// Marks a draft rejected and returns its fingerprint for future suppression.
pub fn reject_learned_workflow(draft: &mut LearnedWorkflowDraft) -> String {
    draft.decision = DraftDecision::Rejected;
    draft.fingerprint.clone()
}

fn build_draft(fingerprint: String, runs: &[&SessionTrace]) -> LearnedWorkflowDraft {
    let canonical = &runs[0];
    let mut source_run_ids: Vec<String> = runs.iter().map(|run| run.run_id.clone()).collect();
    source_run_ids.sort();
    source_run_ids.dedup();

    let mut tasks: Vec<&str> = runs.iter().map(|run| run.task.as_str()).collect();
    tasks.sort_unstable();

    let workflow_name = workflow_name_for(&tasks, &fingerprint);
    let steps = canonical.steps.clone();
    let roles = steps
        .iter()
        .map(|step| crate::role_display_name(&step.role))
        .collect::<Vec<_>>()
        .join(" -> ");
    let example = tasks.first().copied().unwrap_or_default();

    LearnedWorkflowDraft {
        fingerprint,
        workflow_name,
        description: format!(
            "Learned from {} successful run(s) of '{example}'; roles: {roles}",
            runs.len()
        ),
        steps,
        source_run_ids,
        occurrences: runs.len(),
        decision: DraftDecision::Pending,
    }
}

fn build_spec(draft: &LearnedWorkflowDraft) -> WorkflowSpec {
    let ids = assign_step_ids(&draft.steps);

    let steps = draft
        .steps
        .iter()
        .enumerate()
        .map(|(index, observed)| {
            let role = sanitized_role(&observed.role);
            WorkflowStep {
                id: ids[index].clone(),
                no_review: crate::role_id_for_name(&role) != "watchdog",
                role,
                prompt_template: prompt_template(&observed.task_hint),
                depends_on: resolve_depends_on(observed, index, &ids),
                worker: None,
                isolated: observed.isolated,
            }
        })
        .collect();

    WorkflowSpec {
        name: draft.workflow_name.clone(),
        description: draft.description.clone(),
        steps,
    }
}

fn resolve_depends_on(step: &ObservedStep, index: usize, ids: &[String]) -> Vec<String> {
    let mut depends_on: Vec<String> = step
        .depends_on
        .iter()
        .filter(|dep| **dep < ids.len() && **dep != index)
        .map(|dep| ids[*dep].clone())
        .collect();
    depends_on.dedup();
    depends_on
}

/// FNV-1a over the role sequence, isolation flags, and dependency shape.
fn fingerprint_steps(steps: &[ObservedStep]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |text: &str| {
        for byte in text.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };

    for step in steps {
        feed(step.role.trim().to_ascii_lowercase().as_str());
        feed(if step.isolated { "isolated" } else { "shared" });
        for dep in &step.depends_on {
            feed(dep.to_string().as_str());
        }
    }

    format!("{hash:016x}")
}

fn assign_step_ids(steps: &[ObservedStep]) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let mut base = sanitize_identifier(&step.role);
            if base.is_empty() {
                base = "step".to_owned();
            }
            let mut candidate = base.clone();
            let mut suffix = index;
            while !used.insert(candidate.clone()) {
                candidate = format!("{base}-{suffix}");
                suffix += 1;
            }
            candidate
        })
        .collect()
}

// Out-of-range and self-referential dependencies are ignored; cycles drop their steps from waves.
fn wave_indices(steps: &[ObservedStep]) -> Vec<Vec<usize>> {
    let count = steps.len();
    let mut indegree = vec![0_usize; count];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];

    for (index, step) in steps.iter().enumerate() {
        let mut deps: Vec<usize> = step
            .depends_on
            .iter()
            .copied()
            .filter(|dep| *dep < count && *dep != index)
            .collect();
        deps.sort_unstable();
        deps.dedup();
        indegree[index] = deps.len();
        for dep in deps {
            dependents[dep].push(index);
        }
    }

    let mut frontier: Vec<usize> = (0..count).filter(|index| indegree[*index] == 0).collect();
    let mut waves = Vec::new();

    while !frontier.is_empty() {
        let mut next = Vec::new();
        for index in &frontier {
            for dependent in &dependents[*index] {
                indegree[*dependent] -= 1;
                if indegree[*dependent] == 0 {
                    next.push(*dependent);
                }
            }
        }
        next.sort_unstable();
        waves.push(std::mem::take(&mut frontier));
        frontier = next;
    }

    waves
}

fn prompt_template(task_hint: &str) -> String {
    let hint = task_hint.trim();
    if hint.is_empty() {
        "{task}".to_owned()
    } else if hint.contains("{task}") {
        hint.to_owned()
    } else {
        format!("{hint}\n\nTask: {{task}}")
    }
}

fn sanitized_role(role: &str) -> String {
    let role = sanitize_identifier(role);
    if role.is_empty() {
        "hunter".to_owned()
    } else {
        crate::role_id_for_name(&role)
    }
}

fn sanitize_identifier(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn workflow_name_for(tasks: &[&str], fingerprint: &str) -> String {
    let slug = tasks
        .iter()
        .map(|task| sanitize_identifier(task))
        .find(|slug| !slug.is_empty());

    let short = &fingerprint[..fingerprint.len().min(8)];
    match slug {
        Some(slug) => {
            let trimmed: String = slug.chars().take(32).collect();
            let trimmed = trimmed.trim_end_matches('-');
            format!("learned-{trimmed}-{short}")
        }
        None => format!("learned-{short}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(role: &str, hint: &str, depends_on: &[usize], isolated: bool) -> ObservedStep {
        ObservedStep {
            role: role.to_owned(),
            task_hint: hint.to_owned(),
            depends_on: depends_on.to_vec(),
            isolated,
        }
    }

    fn trace(run_id: &str, task: &str, succeeded: bool, steps: Vec<ObservedStep>) -> SessionTrace {
        SessionTrace {
            run_id: run_id.to_owned(),
            task: task.to_owned(),
            succeeded,
            steps,
        }
    }

    fn plan_build_steps() -> Vec<ObservedStep> {
        vec![
            step("planner", "Outline the change", &[], true),
            step("worker", "Implement the plan", &[0], true),
            step("reviewer", "Review VERDICT", &[1], false),
        ]
    }

    fn samples() -> Vec<SessionTrace> {
        vec![
            trace("run-1", "Add pagination", true, plan_build_steps()),
            trace("run-2", "Add search", true, plan_build_steps()),
            trace("run-3", "Add filtering", true, plan_build_steps()),
        ]
    }

    #[test]
    fn mines_repeated_successful_traces() {
        let drafts = detect_repeated_workflows(&samples(), &[], 2);

        assert_eq!(drafts.len(), 1);
        let draft = &drafts[0];
        assert_eq!(draft.occurrences, 3);
        assert_eq!(draft.source_run_ids, vec!["run-1", "run-2", "run-3"]);
        assert_eq!(draft.steps.len(), 3);
        assert_eq!(draft.decision, DraftDecision::Pending);
        assert!(draft.workflow_name.starts_with("learned-"));
        assert!(draft.description.contains("3 successful run(s)"));
    }

    #[test]
    fn fingerprint_is_deterministic_and_task_independent() {
        let mut first = samples();
        first.truncate(1);
        let mut second = samples();
        second.truncate(1);
        second[0].run_id = "other".to_owned();
        second[0].task = "Different wording".to_owned();

        let left = detect_repeated_workflows(&first, &[], 1);
        let right = detect_repeated_workflows(&second, &[], 1);

        assert_eq!(left[0].fingerprint, right[0].fingerprint);
    }

    #[test]
    fn ignores_failed_traces() {
        let traces = vec![
            trace("run-1", "Add pagination", false, plan_build_steps()),
            trace("run-2", "Add search", false, plan_build_steps()),
        ];

        assert!(detect_repeated_workflows(&traces, &[], 1).is_empty());
    }

    #[test]
    fn ignores_single_step_traces() {
        let traces = vec![
            trace(
                "run-1",
                "One shot",
                true,
                vec![step("worker", "Do it", &[], false)],
            ),
            trace(
                "run-2",
                "One shot again",
                true,
                vec![step("worker", "Do it", &[], false)],
            ),
        ];

        assert!(detect_repeated_workflows(&traces, &[], 1).is_empty());
    }

    #[test]
    fn respects_min_occurrences() {
        assert!(detect_repeated_workflows(&samples(), &[], 4).is_empty());
        assert_eq!(detect_repeated_workflows(&samples(), &[], 0).len(), 1);
    }

    #[test]
    fn rejected_fingerprint_suppresses_pattern() {
        let fingerprints = vec![detect_repeated_workflows(&samples(), &[], 2)[0]
            .fingerprint
            .clone()];

        assert!(detect_repeated_workflows(&samples(), &fingerprints, 2).is_empty());
    }

    #[test]
    fn preview_expands_placeholders_and_resolves_waves() {
        let draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);

        let preview = preview_learned_workflow(&draft, "Add export support");

        assert_eq!(preview.sample_task, "Add export support");
        assert_eq!(preview.workflow_name, draft.workflow_name);
        assert_eq!(
            preview.waves,
            vec![vec!["planner"], vec!["worker"], vec!["reviewer"]]
        );
        assert_eq!(preview.resolved_steps.len(), 3);
        assert_eq!(preview.resolved_steps[0].id, "planner");
        assert!(preview.resolved_steps[0]
            .prompt
            .contains("Add export support"));
        assert!(!preview.resolved_steps[0].prompt.contains("{task}"));
        assert_eq!(preview.resolved_steps[1].depends_on, vec!["planner"]);
        assert!(preview.resolved_steps[0].isolated);
    }

    #[test]
    fn preview_places_parallel_roots_in_one_wave() {
        let mut draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);
        draft.steps = vec![
            step("planner", "Plan", &[], false),
            step("reviewer", "Check plan", &[], false),
            step("worker", "Build", &[0, 1], false),
        ];

        let preview = preview_learned_workflow(&draft, "Ship it");

        assert_eq!(preview.waves.len(), 2);
        assert_eq!(preview.waves[0], vec!["planner", "reviewer"]);
        assert_eq!(preview.waves[1], vec!["worker"]);
        assert_eq!(
            preview.resolved_steps[2].depends_on,
            vec!["planner", "reviewer"]
        );
    }

    #[test]
    fn approval_produces_valid_workflow_spec() {
        let mut draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);

        let spec = approve_learned_workflow(&mut draft).expect("draft should be approved");

        assert_eq!(draft.decision, DraftDecision::Approved);
        assert_eq!(spec.name, draft.workflow_name);
        assert_eq!(spec.steps.len(), 3);
        validate_workflow(&spec).expect("generated spec must validate");
        assert_eq!(spec.steps[0].role, "scout");
        assert_eq!(spec.steps[1].depends_on, vec!["planner"]);
        assert!(spec.steps[0].prompt_template.contains("{task}"));
        assert!(
            !spec.steps[2].no_review,
            "reviewer step keeps the review gate"
        );
        assert!(spec.steps[0].no_review);
    }

    #[test]
    fn approval_sanitizes_roles_and_deduplicates_step_ids() {
        let traces = vec![
            trace(
                "run-1",
                "Weird roles",
                true,
                vec![
                    step("Claude Worker", "Do A", &[], false),
                    step("Claude Worker!", "Do B", &[0], false),
                ],
            ),
            trace(
                "run-2",
                "Weird roles",
                true,
                vec![
                    step("Claude Worker", "Do A", &[], false),
                    step("Claude Worker!", "Do B", &[0], false),
                ],
            ),
        ];
        let mut draft = detect_repeated_workflows(&traces, &[], 2).remove(0);

        let spec = approve_learned_workflow(&mut draft).expect("draft should be approved");

        validate_workflow(&spec).expect("sanitized spec must validate");
        assert_eq!(spec.steps[0].id, "claude-worker");
        assert_eq!(spec.steps[1].id, "claude-worker-1");
        assert_eq!(spec.steps[1].depends_on, vec!["claude-worker"]);
    }

    #[test]
    fn rejection_returns_fingerprint_and_blocks_approval() {
        let mut draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);
        let fingerprint = draft.fingerprint.clone();

        assert_eq!(reject_learned_workflow(&mut draft), fingerprint);
        assert_eq!(draft.decision, DraftDecision::Rejected);
        assert!(approve_learned_workflow(&mut draft).is_err());
    }

    #[test]
    fn empty_hints_fall_back_to_task_placeholder() {
        let mut draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);
        draft.steps[0].task_hint = "   ".to_owned();

        let preview = preview_learned_workflow(&draft, "Do the thing");

        assert_eq!(preview.resolved_steps[0].prompt, "Do the thing");
    }

    #[test]
    fn bundled_draft_round_trips_through_serde() {
        let draft = detect_repeated_workflows(&samples(), &[], 2).remove(0);
        let encoded = serde_json::to_string(&draft).expect("draft should serialize");
        let decoded: LearnedWorkflowDraft =
            serde_json::from_str(&encoded).expect("draft should deserialize");

        assert_eq!(decoded, draft);
    }
}
