//! Pure, deterministic agent performance scoring across historical orchestration runs.
//!
//! Aggregates [`RunRecord`] slices into per-(task_kind, worker, model) and per-(worker, model)
//! performance entries, computing success/failure/cancellation rates, mean and median duration,
//! token usage, self-contained USD cost estimates, and a weighted 0–100 composite score.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::RunStatus;
use crate::routing::{classify_task_kind, default_candidates, TaskKind};
use crate::store::RunRecord;

const WEIGHT_SUCCESS: f64 = 0.60;
const WEIGHT_SPEED: f64 = 0.20;
const WEIGHT_COST: f64 = 0.20;

/// Reference duration (60s) at which speed efficiency equals 0.50.
const SPEED_BASELINE_MS: f64 = 60_000.0;

/// Reference per-run cost ($0.25) at which cost efficiency equals 0.50.
const COST_BASELINE_USD: f64 = 0.25;

const FALLBACK_MODEL: &str = "default";
const ALL_TASK_KINDS_LABEL: &str = "all";

/// Aggregated performance metrics for one agent (and optionally one task kind).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPerfEntry {
    pub key: String,
    pub worker: String,
    pub model: String,
    pub task_kind: String,
    pub total_runs: usize,
    pub succeeded_runs: usize,
    pub failed_runs: usize,
    pub cancelled_runs: usize,
    pub success_rate: f64,
    pub avg_duration_ms: u64,
    pub median_duration_ms: u64,
    pub avg_tokens: u64,
    pub avg_estimated_usd: f64,
    pub composite_score: f64,
}

/// Performance breakdown across all supplied runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentPerfReport {
    pub total_runs: usize,
    pub by_task_and_agent: Vec<AgentPerfEntry>,
    pub by_agent: Vec<AgentPerfEntry>,
}

/// Builds a deterministic [`AgentPerfReport`] from historical `runs`.
pub fn build_perf_report(runs: &[RunRecord]) -> AgentPerfReport {
    if runs.is_empty() {
        return AgentPerfReport::default();
    }

    let mut by_task_and_agent_acc: BTreeMap<String, GroupAccumulator> = BTreeMap::new();
    let mut by_agent_acc: BTreeMap<String, GroupAccumulator> = BTreeMap::new();

    for run in runs {
        let (worker, model) = resolve_worker_and_model(run);
        let task_kind: TaskKind = classify_task_kind(&run.prompt);
        let duration_ms = run.updated_at_ms.saturating_sub(run.created_at_ms).max(0) as u64;
        let tokens = total_run_tokens(run);
        let estimated_usd = estimate_run_usd(&worker, &model, run);

        let task_label = task_kind.as_str();
        let task_agent_key = format!("{task_label}:{worker}:{model}");
        by_task_and_agent_acc
            .entry(task_agent_key.clone())
            .or_insert_with(|| GroupAccumulator::new(task_agent_key, &worker, &model, task_label))
            .record(run.status, duration_ms, tokens, estimated_usd);

        let agent_key = format!("{worker}:{model}");
        by_agent_acc
            .entry(agent_key.clone())
            .or_insert_with(|| {
                GroupAccumulator::new(agent_key, &worker, &model, ALL_TASK_KINDS_LABEL)
            })
            .record(run.status, duration_ms, tokens, estimated_usd);
    }

    let mut by_task_and_agent: Vec<AgentPerfEntry> = by_task_and_agent_acc
        .into_values()
        .map(GroupAccumulator::into_entry)
        .collect();
    sort_entries(&mut by_task_and_agent);

    let mut by_agent: Vec<AgentPerfEntry> = by_agent_acc
        .into_values()
        .map(GroupAccumulator::into_entry)
        .collect();
    sort_entries(&mut by_agent);

    AgentPerfReport {
        total_runs: runs.len(),
        by_task_and_agent,
        by_agent,
    }
}

struct GroupAccumulator {
    key: String,
    worker: String,
    model: String,
    task_kind: String,
    total_runs: usize,
    succeeded_runs: usize,
    failed_runs: usize,
    cancelled_runs: usize,
    durations_ms: Vec<u64>,
    total_duration_ms: u128,
    total_tokens: u128,
    total_estimated_usd: f64,
}

impl GroupAccumulator {
    fn new(key: String, worker: &str, model: &str, task_kind: &str) -> Self {
        Self {
            key,
            worker: worker.to_owned(),
            model: model.to_owned(),
            task_kind: task_kind.to_owned(),
            total_runs: 0,
            succeeded_runs: 0,
            failed_runs: 0,
            cancelled_runs: 0,
            durations_ms: Vec::new(),
            total_duration_ms: 0,
            total_tokens: 0,
            total_estimated_usd: 0.0,
        }
    }

    fn record(&mut self, status: RunStatus, duration_ms: u64, tokens: u64, estimated_usd: f64) {
        self.total_runs += 1;
        match status {
            RunStatus::Completed | RunStatus::ReadyForMerge => self.succeeded_runs += 1,
            RunStatus::Failed => self.failed_runs += 1,
            RunStatus::Cancelled => self.cancelled_runs += 1,
            RunStatus::Queued
            | RunStatus::Running
            | RunStatus::Verifying
            | RunStatus::Reviewing => {}
        }
        self.durations_ms.push(duration_ms);
        self.total_duration_ms = self
            .total_duration_ms
            .saturating_add(u128::from(duration_ms));
        self.total_tokens = self.total_tokens.saturating_add(u128::from(tokens));
        self.total_estimated_usd += estimated_usd;
    }

    fn into_entry(mut self) -> AgentPerfEntry {
        let count = self.total_runs.max(1);
        let success_rate = self.succeeded_runs as f64 / count as f64;
        let avg_duration_ms = (self.total_duration_ms / count as u128) as u64;
        let median_duration_ms = median_u64(&mut self.durations_ms);
        let avg_tokens = (self.total_tokens / count as u128) as u64;
        let avg_estimated_usd = self.total_estimated_usd / count as f64;
        let composite_score =
            compute_composite_score(success_rate, avg_duration_ms, avg_estimated_usd);

        AgentPerfEntry {
            key: self.key,
            worker: self.worker,
            model: self.model,
            task_kind: self.task_kind,
            total_runs: self.total_runs,
            succeeded_runs: self.succeeded_runs,
            failed_runs: self.failed_runs,
            cancelled_runs: self.cancelled_runs,
            success_rate,
            avg_duration_ms,
            median_duration_ms,
            avg_tokens,
            avg_estimated_usd,
            composite_score,
        }
    }
}

fn resolve_worker_and_model(run: &RunRecord) -> (String, String) {
    let worker = run
        .routing
        .as_ref()
        .and_then(|r| r.worker)
        .unwrap_or(run.worker)
        .binary_name()
        .to_owned();
    let model = run
        .routing
        .as_ref()
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(FALLBACK_MODEL)
        .to_owned();
    (worker, model)
}

fn total_run_tokens(run: &RunRecord) -> u64 {
    run.input_tokens
        .saturating_add(run.output_tokens)
        .saturating_add(run.cache_read_tokens)
        .saturating_add(run.cache_write_tokens)
}

fn median_u64(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        ((u128::from(values[mid - 1]) + u128::from(values[mid])) / 2) as u64
    }
}

fn compute_composite_score(success_rate: f64, avg_duration_ms: u64, avg_estimated_usd: f64) -> f64 {
    let clamped_success = success_rate.clamp(0.0, 1.0);
    let speed_efficiency = 1.0 / (1.0 + (avg_duration_ms as f64) / SPEED_BASELINE_MS);
    let cost_efficiency = 1.0 / (1.0 + avg_estimated_usd.max(0.0) / COST_BASELINE_USD);
    let raw = 100.0
        * (WEIGHT_SUCCESS * clamped_success
            + WEIGHT_SPEED * speed_efficiency
            + WEIGHT_COST * cost_efficiency);
    raw.clamp(0.0, 100.0)
}

fn sort_entries(entries: &mut [AgentPerfEntry]) {
    entries.sort_by(|a, b| {
        b.composite_score
            .total_cmp(&a.composite_score)
            .then_with(|| b.total_runs.cmp(&a.total_runs))
            .then_with(|| a.key.cmp(&b.key))
    });
}

fn estimate_run_usd(worker: &str, model: &str, run: &RunRecord) -> f64 {
    let (input_rate, output_rate) = model_rates_per_mtok(worker, model);
    let cache_read_rate = input_rate * 0.10;
    let cache_write_rate = input_rate * 1.25;
    (run.input_tokens as f64 * input_rate
        + run.output_tokens as f64 * output_rate
        + run.cache_read_tokens as f64 * cache_read_rate
        + run.cache_write_tokens as f64 * cache_write_rate)
        / 1_000_000.0
}

/// Self-contained token pricing (USD per 1M input/output tokens) without relying on `crate::cost`.
fn model_rates_per_mtok(worker: &str, model: &str) -> (f64, f64) {
    let worker_norm = worker.trim().to_ascii_lowercase();
    let model_norm = model.trim().to_ascii_lowercase();

    if worker_norm == "ollama" || model_norm.contains("ollama") || model_norm.contains("local") {
        return (0.0, 0.0);
    }

    if model_norm != FALLBACK_MODEL {
        if let Some(candidate) = default_candidates().into_iter().find(|c| {
            let cand_model = c.model.to_ascii_lowercase();
            cand_model == model_norm
                || cand_model.contains(&model_norm)
                || model_norm.contains(&cand_model)
        }) {
            return (
                candidate.input_cost_per_mtok,
                candidate.output_cost_per_mtok,
            );
        }
    }

    if model_norm.contains("opus") {
        (15.0, 75.0)
    } else if model_norm.contains("sonnet") {
        (3.0, 15.0)
    } else if model_norm.contains("haiku") {
        (0.80, 4.0)
    } else if model_norm.contains("flash") {
        (0.30, 2.50)
    } else if model_norm.contains("gemini") {
        (1.25, 10.0)
    } else if model_norm.contains("deepseek") {
        (0.10, 0.40)
    } else if model_norm.contains("codex")
        || model_norm.contains("gpt-")
        || model_norm.contains("o3")
        || model_norm.contains("o4")
    {
        (2.50, 10.0)
    } else {
        match worker_norm.as_str() {
            "antigravity" | "agy" => (1.25, 10.0),
            "codex" | "openai" => (2.50, 10.0),
            "deepseek" | "opencode" => (0.20, 0.80),
            "claude" | "claude-oauth" | "anthropic" => (3.0, 15.0),
            _ => (3.0, 15.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::adapter::CliKind;
    use crate::config::RoleModelConfig;
    use crate::workspace::MergePolicy;

    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn make_run(
        id: &str,
        prompt: &str,
        worker: CliKind,
        model: Option<&str>,
        status: RunStatus,
        created_at_ms: i64,
        updated_at_ms: i64,
        input_tokens: u64,
        output_tokens: u64,
    ) -> RunRecord {
        RunRecord {
            routing: model.map(|m| RoleModelConfig {
                worker: Some(worker),
                model: Some(m.to_owned()),
                effort: None,
            }),
            id: id.to_owned(),
            parent_run_id: None,
            role_name: "worker".to_owned(),
            project_root: PathBuf::from("/tmp/repo"),
            prompt: prompt.to_owned(),
            worker,
            reviewer: None,
            status,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens,
            output_tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            created_at_ms,
            updated_at_ms,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: None,
        }
    }

    #[test]
    fn empty_runs_returns_empty_report() {
        let report = build_perf_report(&[]);
        assert_eq!(report.total_runs, 0);
        assert!(report.by_task_and_agent.is_empty());
        assert!(report.by_agent.is_empty());
    }

    #[test]
    fn classifies_multiple_task_kinds_and_aggregates_by_agent() {
        let runs = vec![
            make_run(
                "r1",
                "Design the architecture for plugin loading",
                CliKind::ClaudeOauth,
                Some("claude-opus-5-5"),
                RunStatus::Completed,
                1_000,
                11_000,
                5_000,
                2_000,
            ),
            make_run(
                "r2",
                "Review the PR diff for security issues",
                CliKind::ClaudeOauth,
                Some("claude-opus-5-5"),
                RunStatus::ReadyForMerge,
                2_000,
                12_000,
                4_000,
                1_000,
            ),
            make_run(
                "r3",
                "Fix the crash when parsing empty config",
                CliKind::Agy,
                Some("gemini-4-neon-high"),
                RunStatus::Completed,
                3_000,
                8_000,
                2_000,
                1_000,
            ),
            make_run(
                "r4",
                "Fix typo in README",
                CliKind::Agy,
                Some("gemini-4-neon-high"),
                RunStatus::Completed,
                4_000,
                6_000,
                500,
                200,
            ),
            make_run(
                "r5",
                "Add webhook retry backoff logic",
                CliKind::Agy,
                Some("gemini-4-neon-high"),
                RunStatus::Completed,
                5_000,
                15_000,
                3_000,
                1_500,
            ),
        ];

        let report = build_perf_report(&runs);
        assert_eq!(report.total_runs, 5);
        assert_eq!(report.by_agent.len(), 2);
        assert_eq!(report.by_task_and_agent.len(), 5);

        let opus = report
            .by_agent
            .iter()
            .find(|e| e.key == "claude-oauth:claude-opus-5-5")
            .expect("opus agent entry");
        assert_eq!(opus.total_runs, 2);
        assert_eq!(opus.succeeded_runs, 2);
        assert_eq!(opus.task_kind, "all");
        assert_eq!(opus.avg_tokens, 6_000);

        let task_kinds: Vec<&str> = report
            .by_task_and_agent
            .iter()
            .map(|e| e.task_kind.as_str())
            .collect();
        for expected in ["plan", "review", "debug", "quick_fix", "implement"] {
            assert!(
                task_kinds.contains(&expected),
                "missing task_kind {expected} in {task_kinds:?}"
            );
        }
    }

    #[test]
    fn computes_success_fail_and_cancel_rates() {
        let runs = vec![
            make_run(
                "s1",
                "Build feature A",
                CliKind::Claude,
                Some("claude-sonnet-5-5"),
                RunStatus::Completed,
                0,
                10_000,
                1_000,
                500,
            ),
            make_run(
                "s2",
                "Build feature B",
                CliKind::Claude,
                Some("claude-sonnet-5-5"),
                RunStatus::ReadyForMerge,
                0,
                10_000,
                1_000,
                500,
            ),
            make_run(
                "f1",
                "Build feature C",
                CliKind::Claude,
                Some("claude-sonnet-5-5"),
                RunStatus::Failed,
                0,
                10_000,
                1_000,
                500,
            ),
            make_run(
                "c1",
                "Build feature D",
                CliKind::Claude,
                Some("claude-sonnet-5-5"),
                RunStatus::Cancelled,
                0,
                10_000,
                1_000,
                500,
            ),
            make_run(
                "q1",
                "Build feature E",
                CliKind::Claude,
                Some("claude-sonnet-5-5"),
                RunStatus::Running,
                0,
                10_000,
                1_000,
                500,
            ),
        ];

        let report = build_perf_report(&runs);
        assert_eq!(report.by_agent.len(), 1);
        let entry = &report.by_agent[0];
        assert_eq!(entry.total_runs, 5);
        assert_eq!(entry.succeeded_runs, 2);
        assert_eq!(entry.failed_runs, 1);
        assert_eq!(entry.cancelled_runs, 1);
        assert!((entry.success_rate - 0.4).abs() < 1e-9);
    }

    #[test]
    fn computes_median_duration_for_odd_even_and_clamped_negative_durations() {
        let odd_runs = vec![
            make_run(
                "o1",
                "Implement A",
                CliKind::Codex,
                None,
                RunStatus::Completed,
                5_000,
                2_000, // negative -> clamped to 0
                100,
                50,
            ),
            make_run(
                "o2",
                "Implement B",
                CliKind::Codex,
                None,
                RunStatus::Completed,
                1_000,
                51_000, // 50_000
                100,
                50,
            ),
            make_run(
                "o3",
                "Implement C",
                CliKind::Codex,
                None,
                RunStatus::Completed,
                1_000,
                11_000, // 10_000
                100,
                50,
            ),
        ];
        let odd_report = build_perf_report(&odd_runs);
        let odd_entry = &odd_report.by_agent[0];
        assert_eq!(odd_entry.key, "codex:default");
        assert_eq!(odd_entry.median_duration_ms, 10_000);
        assert_eq!(odd_entry.avg_duration_ms, 20_000);

        let even_runs = vec![
            make_run(
                "e1",
                "Implement A",
                CliKind::OpenCode,
                Some("deepseek-v4.1-flash"),
                RunStatus::Completed,
                0,
                1_000,
                100,
                50,
            ),
            make_run(
                "e2",
                "Implement B",
                CliKind::OpenCode,
                Some("deepseek-v4.1-flash"),
                RunStatus::Completed,
                0,
                9_000,
                100,
                50,
            ),
            make_run(
                "e3",
                "Implement C",
                CliKind::OpenCode,
                Some("deepseek-v4.1-flash"),
                RunStatus::Completed,
                0,
                3_000,
                100,
                50,
            ),
            make_run(
                "e4",
                "Implement D",
                CliKind::OpenCode,
                Some("deepseek-v4.1-flash"),
                RunStatus::Completed,
                0,
                5_000,
                100,
                50,
            ),
        ];
        let even_report = build_perf_report(&even_runs);
        let even_entry = &even_report.by_agent[0];
        assert_eq!(even_entry.median_duration_ms, 4_000);
        assert_eq!(even_entry.avg_duration_ms, 4_500);
    }

    #[test]
    fn sorts_deterministically_by_composite_score_total_runs_and_key() {
        let runs = vec![
            // High success, fast, free -> highest score
            make_run(
                "a1",
                "Implement fast local",
                CliKind::Ollama,
                Some("qwen3-coder-30b"),
                RunStatus::Completed,
                0,
                5_000,
                2_000,
                1_000,
            ),
            // Same stats, 2 runs (should tie on composite_score? No, different worker/model -> tie-test below)
            // Failed expensive slow -> lowest score
            make_run(
                "b1",
                "Implement slow fail",
                CliKind::ClaudeOauth,
                Some("claude-opus-5-5"),
                RunStatus::Failed,
                0,
                180_000,
                200_000,
                100_000,
            ),
            // Medium: 100% success, moderate speed & cost
            make_run(
                "c1",
                "Implement medium",
                CliKind::Agy,
                Some("gemini-4-neon-high"),
                RunStatus::Completed,
                0,
                60_000,
                20_000,
                10_000,
            ),
        ];

        let report = build_perf_report(&runs);
        let keys: Vec<&str> = report.by_agent.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "ollama:qwen3-coder-30b",
                "agy:gemini-4-neon-high",
                "claude-oauth:claude-opus-5-5",
            ]
        );
        for entry in &report.by_agent {
            assert!((0.0..=100.0).contains(&entry.composite_score));
        }
        assert!(report.by_agent[0].avg_estimated_usd.abs() < 1e-12);
        assert!(report.by_agent[2].avg_estimated_usd > report.by_agent[1].avg_estimated_usd);

        // Exact tie-breakers: identical duration, tokens, rate, and success ->
        // higher total_runs wins; equal total_runs breaks by key asc.
        let tie_runs = vec![
            make_run(
                "t1",
                "Implement X",
                CliKind::OpenAi,
                Some("gpt-5"),
                RunStatus::Completed,
                0,
                10_000,
                1_000,
                1_000,
            ),
            make_run(
                "t2",
                "Implement Y",
                CliKind::Codex,
                Some("gpt-5"),
                RunStatus::Completed,
                0,
                10_000,
                1_000,
                1_000,
            ),
            make_run(
                "t3",
                "Implement Z",
                CliKind::Codex,
                Some("gpt-5"),
                RunStatus::Completed,
                0,
                10_000,
                1_000,
                1_000,
            ),
            make_run(
                "t4",
                "Implement W",
                CliKind::OpenRouter,
                Some("gpt-5"),
                RunStatus::Completed,
                0,
                10_000,
                1_000,
                1_000,
            ),
        ];

        let tie_report = build_perf_report(&tie_runs);
        let tie_keys: Vec<&str> = tie_report.by_agent.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            tie_keys,
            vec![
                "codex:gpt-5",  // 2 runs beats 1 run
                "openai:gpt-5", // 1 run, key "openai:gpt-5" < "openrouter:gpt-5"
                "openrouter:gpt-5",
            ]
        );
    }
}
