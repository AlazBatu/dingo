//! Token cost estimation and multi-dimensional cost dashboard aggregation.
//!
//! Converts persisted [`RunRecord`] token counters (`input_tokens`, `output_tokens`,
//! `cache_read_tokens`, `cache_write_tokens`) into estimated USD costs using a
//! per-model pricing table with provider-level [`CliKind`] fallbacks, then
//! aggregates runs by project, model, agent role, and worker backend.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::adapter::CliKind;
use crate::store::RunRecord;

const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// USD pricing per 1,000,000 tokens for each billing category.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    pub cache_read_per_mtok: f64,
    pub cache_write_per_mtok: f64,
}

impl ModelPricing {
    /// Zero-cost pricing used for local inference backends (such as Ollama).
    pub const ZERO: Self = Self {
        input_per_mtok: 0.0,
        output_per_mtok: 0.0,
        cache_read_per_mtok: 0.0,
        cache_write_per_mtok: 0.0,
    };

    /// Computes estimated USD cost from raw token counts.
    pub fn estimate_usd(
        self,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    ) -> f64 {
        let weighted = (input_tokens as f64) * self.input_per_mtok
            + (output_tokens as f64) * self.output_per_mtok
            + (cache_read_tokens as f64) * self.cache_read_per_mtok
            + (cache_write_tokens as f64) * self.cache_write_per_mtok;
        weighted / TOKENS_PER_MILLION
    }
}

/// Indicates whether cost estimation matched a model rule or used a provider fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingSource {
    ModelMatch,
    ProviderDefault,
}

impl PricingSource {
    /// Returns the canonical snake_case label for this pricing source.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelMatch => "model_match",
            Self::ProviderDefault => "provider_default",
        }
    }
}

impl fmt::Display for PricingSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const PRICING_CLAUDE_OPUS: ModelPricing = ModelPricing {
    input_per_mtok: 15.0,
    output_per_mtok: 75.0,
    cache_read_per_mtok: 1.50,
    cache_write_per_mtok: 18.75,
};

const PRICING_CLAUDE_SONNET: ModelPricing = ModelPricing {
    input_per_mtok: 3.0,
    output_per_mtok: 15.0,
    cache_read_per_mtok: 0.30,
    cache_write_per_mtok: 3.75,
};

const PRICING_CLAUDE_HAIKU: ModelPricing = ModelPricing {
    input_per_mtok: 0.80,
    output_per_mtok: 4.0,
    cache_read_per_mtok: 0.08,
    cache_write_per_mtok: 1.00,
};

const PRICING_GEMINI_HYDROGEN: ModelPricing = ModelPricing {
    input_per_mtok: 2.00,
    output_per_mtok: 12.00,
    cache_read_per_mtok: 0.20,
    cache_write_per_mtok: 2.00,
};

const PRICING_GEMINI_NEON: ModelPricing = ModelPricing {
    input_per_mtok: 1.25,
    output_per_mtok: 10.00,
    cache_read_per_mtok: 0.125,
    cache_write_per_mtok: 1.25,
};

const PRICING_GEMINI_PRO: ModelPricing = ModelPricing {
    input_per_mtok: 1.25,
    output_per_mtok: 10.00,
    cache_read_per_mtok: 0.3125,
    cache_write_per_mtok: 1.25,
};

const PRICING_GEMINI_FLASH: ModelPricing = ModelPricing {
    input_per_mtok: 0.30,
    output_per_mtok: 2.50,
    cache_read_per_mtok: 0.075,
    cache_write_per_mtok: 0.30,
};

const PRICING_GPT_5: ModelPricing = ModelPricing {
    input_per_mtok: 1.25,
    output_per_mtok: 10.00,
    cache_read_per_mtok: 0.125,
    cache_write_per_mtok: 1.25,
};

const PRICING_GPT_5_MINI: ModelPricing = ModelPricing {
    input_per_mtok: 0.25,
    output_per_mtok: 2.00,
    cache_read_per_mtok: 0.025,
    cache_write_per_mtok: 0.25,
};

const PRICING_GPT_4_1: ModelPricing = ModelPricing {
    input_per_mtok: 2.00,
    output_per_mtok: 8.00,
    cache_read_per_mtok: 0.50,
    cache_write_per_mtok: 2.00,
};

const PRICING_GPT_4_1_MINI: ModelPricing = ModelPricing {
    input_per_mtok: 0.40,
    output_per_mtok: 1.60,
    cache_read_per_mtok: 0.10,
    cache_write_per_mtok: 0.40,
};

const PRICING_O3: ModelPricing = ModelPricing {
    input_per_mtok: 2.00,
    output_per_mtok: 8.00,
    cache_read_per_mtok: 0.50,
    cache_write_per_mtok: 2.00,
};

const PRICING_O3_MINI: ModelPricing = ModelPricing {
    input_per_mtok: 1.10,
    output_per_mtok: 4.40,
    cache_read_per_mtok: 0.55,
    cache_write_per_mtok: 1.10,
};

const PRICING_O4_MINI: ModelPricing = ModelPricing {
    input_per_mtok: 1.10,
    output_per_mtok: 4.40,
    cache_read_per_mtok: 0.275,
    cache_write_per_mtok: 1.10,
};

const PRICING_CODEX: ModelPricing = ModelPricing {
    input_per_mtok: 1.50,
    output_per_mtok: 6.00,
    cache_read_per_mtok: 0.375,
    cache_write_per_mtok: 1.50,
};

const PRICING_DEEPSEEK_REASONER: ModelPricing = ModelPricing {
    input_per_mtok: 0.55,
    output_per_mtok: 2.19,
    cache_read_per_mtok: 0.14,
    cache_write_per_mtok: 0.55,
};

const PRICING_DEEPSEEK: ModelPricing = ModelPricing {
    input_per_mtok: 0.27,
    output_per_mtok: 1.10,
    cache_read_per_mtok: 0.07,
    cache_write_per_mtok: 0.27,
};

const PRICING_GENERIC_GATEWAY: ModelPricing = ModelPricing {
    input_per_mtok: 1.00,
    output_per_mtok: 5.00,
    cache_read_per_mtok: 0.25,
    cache_write_per_mtok: 1.00,
};

/// Returns `true` when `token` appears in `haystack` bounded by non-alphanumeric characters.
fn contains_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(token) {
        let idx = start + rel;
        let end = idx + token.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Looks up per-million-token USD pricing for a model identifier, or `None` if unrecognized.
pub fn lookup_model_pricing(model: &str) -> Option<ModelPricing> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    // Match DeepSeek before generic "flash" checks so names like "deepseek-v4.1-flash"
    // resolve to DeepSeek rather than Gemini Flash.
    if contains_token(&lower, "deepseek") {
        if contains_token(&lower, "r1") || contains_token(&lower, "reasoner") {
            return Some(PRICING_DEEPSEEK_REASONER);
        }
        return Some(PRICING_DEEPSEEK);
    }

    if contains_token(&lower, "opus") {
        return Some(PRICING_CLAUDE_OPUS);
    }
    if contains_token(&lower, "sonnet") {
        return Some(PRICING_CLAUDE_SONNET);
    }
    if contains_token(&lower, "haiku") {
        return Some(PRICING_CLAUDE_HAIKU);
    }

    if contains_token(&lower, "hydrogen") {
        return Some(PRICING_GEMINI_HYDROGEN);
    }
    if contains_token(&lower, "neon") {
        return Some(PRICING_GEMINI_NEON);
    }
    if contains_token(&lower, "gemini") {
        if contains_token(&lower, "flash") {
            return Some(PRICING_GEMINI_FLASH);
        }
        if contains_token(&lower, "pro") {
            return Some(PRICING_GEMINI_PRO);
        }
        return Some(PRICING_GEMINI_PRO);
    }

    if contains_token(&lower, "gpt-5-mini") || contains_token(&lower, "gpt-5-nano") {
        return Some(PRICING_GPT_5_MINI);
    }
    if contains_token(&lower, "gpt-5") {
        return Some(PRICING_GPT_5);
    }
    if contains_token(&lower, "gpt-4.1-mini") || contains_token(&lower, "gpt-4.1-nano") {
        return Some(PRICING_GPT_4_1_MINI);
    }
    if contains_token(&lower, "gpt-4.1") {
        return Some(PRICING_GPT_4_1);
    }
    if contains_token(&lower, "o4") {
        return Some(PRICING_O4_MINI);
    }
    if contains_token(&lower, "o3-mini") {
        return Some(PRICING_O3_MINI);
    }
    if contains_token(&lower, "o3") {
        return Some(PRICING_O3);
    }
    if contains_token(&lower, "codex") {
        return Some(PRICING_CODEX);
    }

    None
}

/// Returns the default pricing for a worker backend when no specific model rule matches.
pub const fn default_pricing_for_worker(worker: CliKind) -> ModelPricing {
    match worker {
        CliKind::Claude | CliKind::ClaudeOauth | CliKind::Anthropic => PRICING_CLAUDE_SONNET,
        CliKind::Antigravity => PRICING_GEMINI_PRO,
        CliKind::Agy => PRICING_GEMINI_NEON,
        CliKind::OpenAi => PRICING_GPT_4_1,
        CliKind::Codex => PRICING_CODEX,
        CliKind::DeepSeek => PRICING_DEEPSEEK,
        CliKind::OpenCode | CliKind::OpenRouter | CliKind::Refuseless => PRICING_GENERIC_GATEWAY,
        CliKind::Ollama => ModelPricing::ZERO,
    }
}

/// Resolves the effective pricing and source for a `(model, worker)` pair.
///
/// Local [`CliKind::Ollama`] runs always resolve to zero cost.
pub fn resolve_pricing(model: &str, worker: CliKind) -> (ModelPricing, PricingSource) {
    if worker == CliKind::Ollama {
        return (ModelPricing::ZERO, PricingSource::ProviderDefault);
    }
    match lookup_model_pricing(model) {
        Some(pricing) => (pricing, PricingSource::ModelMatch),
        None => (
            default_pricing_for_worker(worker),
            PricingSource::ProviderDefault,
        ),
    }
}

/// Resolves the model name for a run, preferring `record.routing.model` over `worker.binary_name()`.
pub fn resolve_model_name(record: &RunRecord) -> String {
    record
        .routing
        .as_ref()
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| record.worker.binary_name().to_owned())
}

/// Per-run cost estimate derived from persisted token usage and model/provider pricing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunCostEstimate {
    pub run_id: String,
    pub display_name: String,
    pub project_root: PathBuf,
    pub worker: CliKind,
    pub model: String,
    pub role_name: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_usd: f64,
    pub pricing_source: PricingSource,
}

/// Estimates the USD cost and normalized metadata for a single [`RunRecord`].
pub fn estimate_run_cost(record: &RunRecord) -> RunCostEstimate {
    let explicit_model = record
        .routing
        .as_ref()
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let model = resolve_model_name(record);
    let (pricing, pricing_source) = match explicit_model {
        Some(explicit) => resolve_pricing(explicit, record.worker),
        None => (
            default_pricing_for_worker(record.worker),
            PricingSource::ProviderDefault,
        ),
    };

    let estimated_usd = pricing.estimate_usd(
        record.input_tokens,
        record.output_tokens,
        record.cache_read_tokens,
        record.cache_write_tokens,
    );

    let role_name = {
        let trimmed = record.role_name.trim();
        if trimmed.is_empty() {
            "worker".to_owned()
        } else {
            trimmed.to_owned()
        }
    };

    RunCostEstimate {
        run_id: record.id.clone(),
        display_name: record.display_name(),
        project_root: record.project_root.clone(),
        worker: record.worker,
        model,
        role_name,
        input_tokens: record.input_tokens,
        output_tokens: record.output_tokens,
        cache_read_tokens: record.cache_read_tokens,
        cache_write_tokens: record.cache_write_tokens,
        estimated_usd,
        pricing_source,
    }
}

/// Aggregated token and USD cost bucket along one grouping dimension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostBucket {
    pub key: String,
    pub label: String,
    pub runs: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub estimated_usd: f64,
}

/// Multi-dimensional cost summary across a slice of orchestration runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostDashboardReport {
    pub total_runs: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_estimated_usd: f64,
    pub by_project: Vec<CostBucket>,
    pub by_model: Vec<CostBucket>,
    pub by_agent: Vec<CostBucket>,
    pub by_worker: Vec<CostBucket>,
    pub top_runs: Vec<RunCostEstimate>,
}

fn total_run_tokens(est: &RunCostEstimate) -> u64 {
    est.input_tokens
        .saturating_add(est.output_tokens)
        .saturating_add(est.cache_read_tokens)
        .saturating_add(est.cache_write_tokens)
}

fn accumulate_bucket(
    buckets: &mut HashMap<String, CostBucket>,
    key: String,
    label: String,
    est: &RunCostEstimate,
) {
    let run_tokens = total_run_tokens(est);
    let entry = buckets.entry(key.clone()).or_insert_with(|| CostBucket {
        key,
        label,
        runs: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        total_tokens: 0,
        estimated_usd: 0.0,
    });
    entry.runs = entry.runs.saturating_add(1);
    entry.input_tokens = entry.input_tokens.saturating_add(est.input_tokens);
    entry.output_tokens = entry.output_tokens.saturating_add(est.output_tokens);
    entry.cache_read_tokens = entry
        .cache_read_tokens
        .saturating_add(est.cache_read_tokens);
    entry.cache_write_tokens = entry
        .cache_write_tokens
        .saturating_add(est.cache_write_tokens);
    entry.total_tokens = entry.total_tokens.saturating_add(run_tokens);
    entry.estimated_usd += est.estimated_usd;
}

fn finalize_buckets(buckets: HashMap<String, CostBucket>) -> Vec<CostBucket> {
    let mut out: Vec<CostBucket> = buckets.into_values().collect();
    out.sort_by(|a, b| {
        b.estimated_usd
            .total_cmp(&a.estimated_usd)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| b.runs.cmp(&a.runs))
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

/// Builds a complete [`CostDashboardReport`] from `runs`, retaining up to `top_limit` highest-cost runs.
pub fn build_cost_dashboard(runs: &[RunRecord], top_limit: usize) -> CostDashboardReport {
    let mut total_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_cache_read_tokens = 0u64;
    let mut total_cache_write_tokens = 0u64;
    let mut total_estimated_usd = 0.0f64;

    let mut by_project: HashMap<String, CostBucket> = HashMap::new();
    let mut by_model: HashMap<String, CostBucket> = HashMap::new();
    let mut by_agent: HashMap<String, CostBucket> = HashMap::new();
    let mut by_worker: HashMap<String, CostBucket> = HashMap::new();
    let mut estimates = Vec::with_capacity(runs.len());

    for record in runs {
        let est = estimate_run_cost(record);

        total_input_tokens = total_input_tokens.saturating_add(est.input_tokens);
        total_output_tokens = total_output_tokens.saturating_add(est.output_tokens);
        total_cache_read_tokens = total_cache_read_tokens.saturating_add(est.cache_read_tokens);
        total_cache_write_tokens = total_cache_write_tokens.saturating_add(est.cache_write_tokens);
        total_estimated_usd += est.estimated_usd;

        let project_key = est.project_root.to_string_lossy().into_owned();
        let project_label = est
            .project_root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| project_key.clone());
        accumulate_bucket(&mut by_project, project_key, project_label, &est);

        let model_key = est.model.to_ascii_lowercase();
        let model_label = est.model.clone();
        accumulate_bucket(&mut by_model, model_key, model_label, &est);

        let agent_key = est.role_name.to_ascii_lowercase();
        let agent_label = est.role_name.clone();
        accumulate_bucket(&mut by_agent, agent_key, agent_label, &est);

        let worker_key = est.worker.binary_name().to_owned();
        let worker_label = worker_key.clone();
        accumulate_bucket(&mut by_worker, worker_key, worker_label, &est);

        estimates.push(est);
    }

    estimates.sort_by(|a, b| {
        b.estimated_usd
            .total_cmp(&a.estimated_usd)
            .then_with(|| total_run_tokens(b).cmp(&total_run_tokens(a)))
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    estimates.truncate(top_limit);

    CostDashboardReport {
        total_runs: runs.len(),
        total_input_tokens,
        total_output_tokens,
        total_cache_read_tokens,
        total_cache_write_tokens,
        total_estimated_usd,
        by_project: finalize_buckets(by_project),
        by_model: finalize_buckets(by_model),
        by_agent: finalize_buckets(by_agent),
        by_worker: finalize_buckets(by_worker),
        top_runs: estimates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoleModelConfig;
    use crate::engine::RunStatus;
    use crate::workspace::MergePolicy;

    fn assert_close(actual: f64, expected: f64) {
        let diff = (actual - expected).abs();
        assert!(
            diff < 1e-9,
            "expected {expected:.12}, got {actual:.12} (diff {diff:.12})"
        );
    }

    fn make_run(
        id: &str,
        project_root: &str,
        worker: CliKind,
        model: Option<&str>,
        role_name: &str,
        tokens: (u64, u64, u64, u64),
    ) -> RunRecord {
        RunRecord {
            routing: model.map(|m| RoleModelConfig {
                worker: Some(worker),
                model: Some(m.to_owned()),
                effort: None,
            }),
            id: id.to_owned(),
            parent_run_id: None,
            role_name: role_name.to_owned(),
            project_root: PathBuf::from(project_root),
            prompt: format!("run {id}"),
            worker,
            reviewer: None,
            status: RunStatus::Completed,
            merge_policy: MergePolicy::ManualApproval,
            input_tokens: tokens.0,
            output_tokens: tokens.1,
            cache_read_tokens: tokens.2,
            cache_write_tokens: tokens.3,
            session_id: None,
            compacted_context: None,
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            summary: None,
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some(format!("Agent-{id}")),
        }
    }

    #[test]
    fn pricing_table_matches_all_supported_model_families() {
        assert_eq!(
            lookup_model_pricing("claude-opus-4-6"),
            Some(PRICING_CLAUDE_OPUS)
        );
        assert_eq!(
            lookup_model_pricing("anthropic/claude-sonnet-5-5"),
            Some(PRICING_CLAUDE_SONNET)
        );
        assert_eq!(
            lookup_model_pricing("claude-3-5-haiku-latest"),
            Some(PRICING_CLAUDE_HAIKU)
        );

        assert_eq!(
            lookup_model_pricing("gemini-2.5-pro"),
            Some(PRICING_GEMINI_PRO)
        );
        assert_eq!(
            lookup_model_pricing("gemini-3.8-flash"),
            Some(PRICING_GEMINI_FLASH)
        );
        assert_eq!(
            lookup_model_pricing("gemini-4-neon-medium"),
            Some(PRICING_GEMINI_NEON)
        );
        assert_eq!(
            lookup_model_pricing("Gemini 4 Hydrogen (High)"),
            Some(PRICING_GEMINI_HYDROGEN)
        );

        assert_eq!(lookup_model_pricing("gpt-5"), Some(PRICING_GPT_5));
        assert_eq!(lookup_model_pricing("gpt-5-codex"), Some(PRICING_GPT_5));
        assert_eq!(lookup_model_pricing("gpt-5-mini"), Some(PRICING_GPT_5_MINI));
        assert_eq!(lookup_model_pricing("gpt-4.1"), Some(PRICING_GPT_4_1));
        assert_eq!(
            lookup_model_pricing("gpt-4.1-mini"),
            Some(PRICING_GPT_4_1_MINI)
        );
        assert_eq!(lookup_model_pricing("openai/o3"), Some(PRICING_O3));
        assert_eq!(lookup_model_pricing("o3-mini"), Some(PRICING_O3_MINI));
        assert_eq!(lookup_model_pricing("o4-mini"), Some(PRICING_O4_MINI));
        assert_eq!(lookup_model_pricing("codex-mini"), Some(PRICING_CODEX));

        assert_eq!(
            lookup_model_pricing("deepseek-v4.1-flash"),
            Some(PRICING_DEEPSEEK)
        );
        assert_eq!(
            lookup_model_pricing("deepseek-r1"),
            Some(PRICING_DEEPSEEK_REASONER)
        );

        // Token-boundary guard prevents false positives on "o3"/"o4".
        assert_eq!(lookup_model_pricing("qwen3-coder-30b"), None);
        assert_eq!(lookup_model_pricing("video4-model"), None);
        assert_eq!(lookup_model_pricing("  "), None);
    }

    #[test]
    fn resolve_model_name_and_provider_fallbacks() {
        let mut with_model = make_run(
            "r1",
            "/repo/a",
            CliKind::ClaudeOauth,
            Some("  claude-opus-5-5  "),
            "planner",
            (0, 0, 0, 0),
        );
        assert_eq!(resolve_model_name(&with_model), "claude-opus-5-5");

        with_model.routing = Some(RoleModelConfig {
            worker: Some(CliKind::ClaudeOauth),
            model: Some("   ".to_owned()),
            effort: None,
        });
        assert_eq!(resolve_model_name(&with_model), "claude-oauth");

        with_model.routing = None;
        assert_eq!(resolve_model_name(&with_model), "claude-oauth");

        let est_default = estimate_run_cost(&with_model);
        assert_eq!(est_default.pricing_source, PricingSource::ProviderDefault);
        assert_eq!(est_default.model, "claude-oauth");

        let ollama_run = make_run(
            "r2",
            "/repo/a",
            CliKind::Ollama,
            Some("deepseek-r1:14b"),
            "worker",
            (500_000, 200_000, 100_000, 0),
        );
        let est_ollama = estimate_run_cost(&ollama_run);
        assert_eq!(est_ollama.pricing_source, PricingSource::ProviderDefault);
        assert_close(est_ollama.estimated_usd, 0.0);
    }

    #[test]
    fn cache_discount_and_cache_write_calculation() {
        // Claude Sonnet: $3/M in, $15/M out, $0.30/M cache_read (90% off), $3.75/M cache_write.
        let cached_run = make_run(
            "cached",
            "/repo/alpha",
            CliKind::ClaudeOauth,
            Some("claude-sonnet-5-5"),
            "worker",
            (100_000, 50_000, 1_000_000, 200_000),
        );
        let uncached_equivalent = make_run(
            "uncached",
            "/repo/alpha",
            CliKind::ClaudeOauth,
            Some("claude-sonnet-5-5"),
            "worker",
            (1_300_000, 50_000, 0, 0),
        );

        let est_cached = estimate_run_cost(&cached_run);
        let est_uncached = estimate_run_cost(&uncached_equivalent);

        // 0.1*3 + 0.05*15 + 1.0*0.30 + 0.2*3.75 = 0.30 + 0.75 + 0.30 + 0.75 = 2.10
        assert_close(est_cached.estimated_usd, 2.10);
        // 1.3*3 + 0.05*15 = 3.90 + 0.75 = 4.65
        assert_close(est_uncached.estimated_usd, 4.65);
        assert!(est_cached.estimated_usd < est_uncached.estimated_usd);
        assert_eq!(est_cached.pricing_source, PricingSource::ModelMatch);
    }

    #[test]
    fn empty_runs_produces_zeroed_dashboard() {
        let report = build_cost_dashboard(&[], 10);
        assert_eq!(report.total_runs, 0);
        assert_eq!(report.total_input_tokens, 0);
        assert_eq!(report.total_output_tokens, 0);
        assert_eq!(report.total_cache_read_tokens, 0);
        assert_eq!(report.total_cache_write_tokens, 0);
        assert_close(report.total_estimated_usd, 0.0);
        assert!(report.by_project.is_empty());
        assert!(report.by_model.is_empty());
        assert!(report.by_agent.is_empty());
        assert!(report.by_worker.is_empty());
        assert!(report.top_runs.is_empty());
    }

    #[test]
    fn aggregates_by_project_model_agent_worker_and_sorts_deterministically() {
        let runs = vec![
            make_run(
                "run-b",
                "/work/proj-a",
                CliKind::ClaudeOauth,
                Some("claude-opus-5-5"),
                "reviewer",
                (1_000_000, 0, 0, 0), // $15.00
            ),
            make_run(
                "run-a",
                "/work/proj-a",
                CliKind::ClaudeOauth,
                Some("claude-opus-5-5"),
                "worker",
                (1_000_000, 0, 0, 0), // $15.00 (tie on USD & tokens -> run-a before run-b)
            ),
            make_run(
                "run-c",
                "/work/proj-b",
                CliKind::Agy,
                Some("gemini-4-neon-high"),
                "planner",
                (1_000_000, 100_000, 0, 0), // $1.25 + $1.00 = $2.25
            ),
            make_run(
                "run-d",
                "/work/proj-b",
                CliKind::Codex,
                None, // provider default: codex ($1.50 in, $6.00 out)
                "worker",
                (1_000_000, 500_000, 0, 0), // $1.50 + $3.00 = $4.50
            ),
        ];

        let report = build_cost_dashboard(&runs, 2);
        assert_eq!(report.total_runs, 4);
        assert_eq!(report.total_input_tokens, 4_000_000);
        assert_eq!(report.total_output_tokens, 600_000);
        assert_close(report.total_estimated_usd, 36.75);

        // by_project: proj-a ($30.00) then proj-b ($6.75)
        assert_eq!(report.by_project.len(), 2);
        assert_eq!(report.by_project[0].key, "/work/proj-a");
        assert_eq!(report.by_project[0].label, "proj-a");
        assert_eq!(report.by_project[0].runs, 2);
        assert_close(report.by_project[0].estimated_usd, 30.0);
        assert_eq!(report.by_project[1].key, "/work/proj-b");
        assert_close(report.by_project[1].estimated_usd, 6.75);

        // by_model: claude-opus-5-5 ($30.00), codex ($4.50), gemini-4-neon-high ($2.25)
        assert_eq!(report.by_model.len(), 3);
        assert_eq!(report.by_model[0].key, "claude-opus-5-5");
        assert_eq!(report.by_model[1].key, "codex");
        assert_eq!(report.by_model[2].key, "gemini-4-neon-high");

        // by_agent: worker ($19.50 = $15 + $4.50), reviewer ($15.00), planner ($2.25)
        assert_eq!(report.by_agent.len(), 3);
        assert_eq!(report.by_agent[0].key, "worker");
        assert_eq!(report.by_agent[0].runs, 2);
        assert_close(report.by_agent[0].estimated_usd, 19.50);
        assert_eq!(report.by_agent[1].key, "reviewer");
        assert_eq!(report.by_agent[2].key, "planner");

        // by_worker: claude-oauth ($30.00), codex ($4.50), agy ($2.25)
        assert_eq!(report.by_worker.len(), 3);
        assert_eq!(report.by_worker[0].key, "claude-oauth");
        assert_eq!(report.by_worker[1].key, "codex");
        assert_eq!(report.by_worker[2].key, "agy");

        // top_runs: truncated to 2; tie between run-a and run-b broken deterministically by run_id asc.
        assert_eq!(report.top_runs.len(), 2);
        assert_eq!(report.top_runs[0].run_id, "run-a");
        assert_eq!(report.top_runs[1].run_id, "run-b");
    }

    #[test]
    fn bucket_tie_breakers_order_by_tokens_runs_then_key() {
        let runs = vec![
            make_run(
                "r-z",
                "/work/z-proj",
                CliKind::Ollama,
                None,
                "worker",
                (100, 0, 0, 0),
            ),
            make_run(
                "r-a",
                "/work/a-proj",
                CliKind::Ollama,
                None,
                "worker",
                (100, 0, 0, 0),
            ),
            make_run(
                "r-big",
                "/work/m-proj",
                CliKind::Ollama,
                None,
                "worker",
                (500, 0, 0, 0),
            ),
        ];

        let report = build_cost_dashboard(&runs, 10);
        // All have $0.00 cost: m-proj wins on total_tokens (500), then a-proj before z-proj by key.
        assert_eq!(report.by_project.len(), 3);
        assert_eq!(report.by_project[0].key, "/work/m-proj");
        assert_eq!(report.by_project[1].key, "/work/a-proj");
        assert_eq!(report.by_project[2].key, "/work/z-proj");
    }

    #[test]
    fn all_public_types_round_trip_serde_json() {
        let runs = vec![make_run(
            "serde-1",
            "/work/dingo",
            CliKind::ClaudeOauth,
            Some("claude-sonnet-5-5"),
            "worker",
            (10_000, 2_000, 50_000, 1_000),
        )];
        let report = build_cost_dashboard(&runs, 5);
        let json = serde_json::to_string(&report).expect("serialize CostDashboardReport");
        let decoded: CostDashboardReport =
            serde_json::from_str(&json).expect("deserialize CostDashboardReport");
        assert_eq!(report, decoded);

        let pricing = PRICING_CLAUDE_SONNET;
        let p_json = serde_json::to_string(&pricing).expect("serialize ModelPricing");
        let p_decoded: ModelPricing =
            serde_json::from_str(&p_json).expect("deserialize ModelPricing");
        assert_eq!(pricing, p_decoded);
    }

    #[test]
    fn all_provider_defaults_are_valid_and_discounted_for_cache() {
        let providers = [
            CliKind::Claude,
            CliKind::OpenCode,
            CliKind::ClaudeOauth,
            CliKind::Antigravity,
            CliKind::Agy,
            CliKind::OpenAi,
            CliKind::OpenRouter,
            CliKind::DeepSeek,
            CliKind::Ollama,
            CliKind::Anthropic,
            CliKind::Refuseless,
            CliKind::Codex,
        ];

        for worker in providers {
            let p = default_pricing_for_worker(worker);
            assert!(p.input_per_mtok.is_finite() && p.input_per_mtok >= 0.0);
            assert!(p.output_per_mtok.is_finite() && p.output_per_mtok >= p.input_per_mtok);
            assert!(p.cache_read_per_mtok.is_finite() && p.cache_read_per_mtok >= 0.0);
            assert!(p.cache_write_per_mtok.is_finite() && p.cache_write_per_mtok >= 0.0);
            if worker == CliKind::Ollama {
                assert_eq!(p, ModelPricing::ZERO);
            } else {
                assert!(p.input_per_mtok > 0.0);
                assert!(p.cache_read_per_mtok < p.input_per_mtok);
            }
        }
        assert_eq!(PricingSource::ModelMatch.to_string(), "model_match");
        assert_eq!(
            PricingSource::ProviderDefault.to_string(),
            "provider_default"
        );
    }

    #[test]
    fn edge_cases_top_limit_zero_and_root_project_and_blank_role() {
        let runs = vec![
            make_run(
                "r-1",
                "/",
                CliKind::OpenAi,
                Some("unknown-x"),
                "  ",
                (100, 10, 0, 0),
            ),
            make_run(
                "r-2",
                "/tmp/p",
                CliKind::Ollama,
                None,
                "architect",
                (500, 0, 0, 0),
            ),
            make_run(
                "r-3",
                "/tmp/p",
                CliKind::Ollama,
                None,
                "architect",
                (1_000, 0, 0, 0),
            ),
        ];

        let zero_top = build_cost_dashboard(&runs, 0);
        assert!(zero_top.top_runs.is_empty());
        assert_eq!(zero_top.by_project[0].key, "/");
        assert_eq!(zero_top.by_project[0].label, "/");
        assert_eq!(zero_top.by_agent[0].key, "worker");

        let all_top = build_cost_dashboard(&runs, 10);
        assert_eq!(all_top.top_runs.len(), 3);
        assert_eq!(all_top.top_runs[0].run_id, "r-1");
        // Among $0.00 runs, r-3 (1000 tokens) precedes r-2 (500 tokens).
        assert_eq!(all_top.top_runs[1].run_id, "r-3");
        assert_eq!(all_top.top_runs[2].run_id, "r-2");
    }
}
