//! Smart model routing (P0): heuristic task classification, quota-aware candidate
//! selection, budget-tier scoring, and manual pin preservation.
//!
//! The router is intentionally pure: it never starts a process or reads the
//! environment. Callers gather the available [`RoutingCandidate`]s, an optional
//! [`QuotaSnapshot`], and the operator's pin, then feed a [`RoutingRequest`] into
//! [`recommend_route`].
//!
//! Precedence is fixed and non-negotiable: a manual pin always wins, even when the
//! pinned provider is out of quota. Quota filtering only applies to automatic picks.

use serde::{Deserialize, Serialize};

use crate::quota::QuotaSnapshot;

/// Fallback identifiers used when a pin cannot be resolved against the candidate list.
const FALLBACK_WORKER: &str = "default";
const FALLBACK_MODEL: &str = "default";

/// Shape of the work a prompt asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Plan,
    Implement,
    Review,
    Debug,
    QuickFix,
}

impl TaskKind {
    /// Stable label used in reasons, logs, and serialized payloads.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Implement => "implement",
            Self::Review => "review",
            Self::Debug => "debug",
            Self::QuickFix => "quick_fix",
        }
    }
}

impl std::fmt::Display for TaskKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much the caller is willing to spend on this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetTier {
    Low,
    Balanced,
    High,
}

impl BudgetTier {
    /// Stable label used in reasons and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Balanced => "balanced",
            Self::High => "high",
        }
    }
}

impl std::fmt::Display for BudgetTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reasoning effort attached to a routing decision.
///
/// This is the routing-local three-step scale. It maps onto
/// [`crate::config::EffortLevel`] with `XHigh` reserved for explicit operator
/// overrides outside the P0 router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    Low,
    Medium,
    High,
}

impl EffortLevel {
    /// Stable label used in reasons and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    fn down(self) -> Self {
        match self {
            Self::Low => Self::Low,
            Self::Medium => Self::Low,
            Self::High => Self::Medium,
        }
    }

    fn up(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::High,
        }
    }
}

impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One routable worker/model pair with pricing and a coarse quality ranking.
///
/// `quality_tier` is a 1-5 ordinal supplied by configuration: 1 is a cheap local
/// model, 5 is the strongest available reasoning model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingCandidate {
    pub worker: String,
    pub model: String,
    pub input_cost_per_mtok: f64,
    pub output_cost_per_mtok: f64,
    pub quality_tier: u8,
}

/// Operator-supplied override. Any populated field wins over automatic routing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PinnedOverride {
    pub worker: Option<String>,
    pub model: Option<String>,
    pub effort: Option<EffortLevel>,
}

impl PinnedOverride {
    /// True when at least one field is actually pinned.
    fn is_set(&self) -> bool {
        self.worker.is_some() || self.model.is_some() || self.effort.is_some()
    }
}

/// Everything the router needs to produce a recommendation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingRequest {
    pub task_kind: TaskKind,
    pub budget: BudgetTier,
    pub pinned: Option<PinnedOverride>,
    pub quota: Option<QuotaSnapshot>,
    pub candidates: Vec<RoutingCandidate>,
}

/// Chosen worker/model/effort plus a human-readable justification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingRecommendation {
    pub worker: String,
    pub model: String,
    pub effort: EffortLevel,
    pub reason: String,
    pub respected_manual_pin: bool,
}

/// Classifies a prompt into a coarse task kind using Turkish + English keyword heuristics.
///
/// The classifier is deliberately simple and deterministic. It normalizes case and
/// punctuation, then checks keyword groups in priority order: quick fix, review,
/// debug, plan, and finally `Implement` as the default. Matching is prefix-based on
/// words so inflected forms ("planla", "reviewing") still hit; multi-word phrases
/// must appear contiguously.
pub fn classify_task_kind(prompt: &str) -> TaskKind {
    let hay = normalize(prompt);
    if hay.is_empty() {
        return TaskKind::Implement;
    }
    if matches_any(&hay, QUICK_FIX_PATTERNS) {
        return TaskKind::QuickFix;
    }
    if matches_any(&hay, REVIEW_PATTERNS) {
        return TaskKind::Review;
    }
    if matches_any(&hay, DEBUG_PATTERNS) {
        return TaskKind::Debug;
    }
    if matches_any(&hay, PLAN_PATTERNS) {
        return TaskKind::Plan;
    }
    TaskKind::Implement
}

/// Returns a sensible starting catalog for automatic routing.
///
/// Costs are USD per million tokens and follow public list prices; the list is a
/// baseline that configuration may replace entirely.
pub fn default_candidates() -> Vec<RoutingCandidate> {
    vec![
        RoutingCandidate {
            worker: "claude-oauth".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            input_cost_per_mtok: 15.0,
            output_cost_per_mtok: 75.0,
            quality_tier: 5,
        },
        RoutingCandidate {
            worker: "claude-oauth".to_owned(),
            model: "claude-sonnet-5-5".to_owned(),
            input_cost_per_mtok: 3.0,
            output_cost_per_mtok: 15.0,
            quality_tier: 4,
        },
        RoutingCandidate {
            worker: "antigravity".to_owned(),
            model: "gemini-4-neon-high".to_owned(),
            input_cost_per_mtok: 1.25,
            output_cost_per_mtok: 10.0,
            quality_tier: 4,
        },
        RoutingCandidate {
            worker: "antigravity".to_owned(),
            model: "gemini-3.8-flash".to_owned(),
            input_cost_per_mtok: 0.30,
            output_cost_per_mtok: 2.50,
            quality_tier: 2,
        },
        RoutingCandidate {
            worker: "opencode".to_owned(),
            model: "deepseek-v4.1-flash".to_owned(),
            input_cost_per_mtok: 0.10,
            output_cost_per_mtok: 0.40,
            quality_tier: 2,
        },
        RoutingCandidate {
            worker: "ollama".to_owned(),
            model: "qwen3-coder-30b".to_owned(),
            input_cost_per_mtok: 0.0,
            output_cost_per_mtok: 0.0,
            quality_tier: 1,
        },
    ]
}

/// Picks the worker/model/effort for `req`.
///
/// Rules, in order:
/// 1. A populated [`PinnedOverride`] is honored verbatim and never quota-filtered.
/// 2. Candidates whose provider reports zero remaining quota are skipped.
/// 3. Candidates below the task's minimum quality tier are skipped unless that would
///    leave nothing.
/// 4. The budget tier picks the winner: `Low` = cheapest, `High` = highest quality,
///    `Balanced` = quality/cost blend weighted by task kind.
///
/// Returns `None` only when there is nothing routable: no candidates, no pin, and
/// every candidate is quota-exhausted.
pub fn recommend_route(req: &RoutingRequest) -> Option<RoutingRecommendation> {
    if let Some(pin) = req.pinned.as_ref().filter(|p| p.is_set()) {
        return Some(pinned_recommendation(req, pin));
    }

    let eligible = eligible_indices(req);
    let (pool, floor_relaxed) = pool_for(req, &eligible);
    let position = pick_best(req, &pool)?;
    let candidate = &req.candidates[pool[position]];
    let effort = effort_for(req.task_kind, req.budget);
    let cost = estimated_cost(candidate, req.task_kind);

    let mut reason = format!(
        "budget={} task={} -> {}/{} (tier {}, est ${:.4}); effort={}",
        req.budget,
        req.task_kind,
        candidate.worker,
        candidate.model,
        candidate.quality_tier,
        cost,
        effort
    );
    if floor_relaxed {
        reason.push_str(&format!(
            "; quality floor relaxed (no candidate reached tier {})",
            min_quality(req.task_kind)
        ));
    }
    let skipped = req.candidates.len().saturating_sub(eligible.len());
    if skipped > 0 {
        reason.push_str(&format!("; skipped {skipped} quota-exhausted candidate(s)"));
    }

    Some(RoutingRecommendation {
        worker: candidate.worker.clone(),
        model: candidate.model.clone(),
        effort,
        reason,
        respected_manual_pin: false,
    })
}

fn pinned_recommendation(req: &RoutingRequest, pin: &PinnedOverride) -> RoutingRecommendation {
    let eligible = eligible_indices(req);
    let (pool, _) = pool_for(req, &eligible);
    let base_index = pick_best(req, &pool).map(|position| pool[position]);
    let auto_effort = effort_for(req.task_kind, req.budget);

    let worker = pin
        .worker
        .clone()
        .or_else(|| base_index.map(|idx| req.candidates[idx].worker.clone()))
        .unwrap_or_else(|| FALLBACK_WORKER.to_owned());

    // A pinned worker without a pinned model still deserves that worker's best
    // model, not whatever the global winner was.
    let worker_pool: Vec<usize> = (0..req.candidates.len())
        .filter(|&idx| req.candidates[idx].worker.eq_ignore_ascii_case(&worker))
        .collect();
    let model = pin
        .model
        .clone()
        .or_else(|| {
            pick_best(req, &worker_pool)
                .map(|position| req.candidates[worker_pool[position]].model.clone())
        })
        .or_else(|| base_index.map(|idx| req.candidates[idx].model.clone()))
        .unwrap_or_else(|| FALLBACK_MODEL.to_owned());

    let effort = pin.effort.unwrap_or(auto_effort);

    let quota_note = match req.quota.as_ref() {
        Some(snapshot) if candidate_exhausted(snapshot, &worker, &model) => {
            "; quota exhaustion overridden by manual pin"
        }
        _ => "",
    };

    RoutingRecommendation {
        reason: format!(
            "manual pin honored (worker={worker}, model={model}, effort={effort}){quota_note}"
        ),
        worker,
        model,
        effort,
        respected_manual_pin: true,
    }
}

/// Candidate indices whose provider still has quota. Unknown providers pass.
fn eligible_indices(req: &RoutingRequest) -> Vec<usize> {
    (0..req.candidates.len())
        .filter(|&idx| match req.quota.as_ref() {
            Some(snapshot) => {
                let candidate = &req.candidates[idx];
                !candidate_exhausted(snapshot, &candidate.worker, &candidate.model)
            }
            None => true,
        })
        .collect()
}

/// Applies the task's quality floor, returning the pool and whether it was relaxed.
fn pool_for(req: &RoutingRequest, eligible: &[usize]) -> (Vec<usize>, bool) {
    let floor = min_quality(req.task_kind);
    let mut pool: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|&idx| req.candidates[idx].quality_tier >= floor)
        .collect();
    if pool.is_empty() && !eligible.is_empty() {
        pool.extend_from_slice(eligible);
        return (pool, true);
    }
    (pool, false)
}

/// Orders the pool by budget strategy and returns the winning position.
fn pick_best(req: &RoutingRequest, pool: &[usize]) -> Option<usize> {
    if pool.is_empty() {
        return None;
    }

    let costs: Vec<f64> = pool
        .iter()
        .map(|&idx| estimated_cost(&req.candidates[idx], req.task_kind))
        .collect();
    let max_cost = costs.iter().copied().fold(0.0_f64, f64::max);
    let quality = |position: usize| req.candidates[pool[position]].quality_tier.min(5);

    let mut order: Vec<usize> = (0..pool.len()).collect();
    match req.budget {
        BudgetTier::Low => order.sort_by(|&a, &b| {
            costs[a]
                .total_cmp(&costs[b])
                .then_with(|| quality(b).cmp(&quality(a)))
                .then_with(|| a.cmp(&b))
        }),
        BudgetTier::High => order.sort_by(|&a, &b| {
            quality(b)
                .cmp(&quality(a))
                .then_with(|| costs[a].total_cmp(&costs[b]))
                .then_with(|| a.cmp(&b))
        }),
        BudgetTier::Balanced => {
            let scores: Vec<f64> = (0..pool.len())
                .map(|position| {
                    balanced_score(quality(position), costs[position], max_cost, req.task_kind)
                })
                .collect();
            order.sort_by(|&a, &b| {
                scores[b]
                    .total_cmp(&scores[a])
                    .then_with(|| costs[a].total_cmp(&costs[b]))
                    .then_with(|| a.cmp(&b))
            });
        }
    }

    order.first().copied()
}

/// Quality-dominant blend for cheap tasks, cost-dominant for trivial ones.
fn balanced_score(quality_tier: u8, cost: f64, max_cost: f64, task: TaskKind) -> f64 {
    let cost_weight = match task {
        TaskKind::QuickFix => 0.70,
        TaskKind::Implement | TaskKind::Debug => 0.50,
        TaskKind::Plan | TaskKind::Review => 0.35,
    };
    let quality_norm = f64::from(quality_tier.min(5)) / 5.0;
    let cost_norm = if max_cost > 0.0 {
        (cost / max_cost).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (1.0 - cost_weight) * quality_norm + cost_weight * (1.0 - cost_norm)
}

/// Static token budget per task kind, used for comparable cost estimates.
fn estimated_tokens(task: TaskKind) -> (u64, u64) {
    match task {
        TaskKind::Plan => (6_000, 2_500),
        TaskKind::Implement => (8_000, 4_000),
        TaskKind::Review => (10_000, 1_500),
        TaskKind::Debug => (8_000, 3_000),
        TaskKind::QuickFix => (1_500, 400),
    }
}

fn estimated_cost(candidate: &RoutingCandidate, task: TaskKind) -> f64 {
    let (input_tokens, output_tokens) = estimated_tokens(task);
    candidate.input_cost_per_mtok * input_tokens as f64 / 1_000_000.0
        + candidate.output_cost_per_mtok * output_tokens as f64 / 1_000_000.0
}

/// Minimum quality tier a task needs before the floor is relaxed.
fn min_quality(task: TaskKind) -> u8 {
    match task {
        TaskKind::Plan | TaskKind::Review => 3,
        TaskKind::Implement | TaskKind::Debug => 2,
        TaskKind::QuickFix => 1,
    }
}

fn effort_for(task: TaskKind, budget: BudgetTier) -> EffortLevel {
    let base = match task {
        TaskKind::Plan => EffortLevel::High,
        TaskKind::Implement | TaskKind::Review | TaskKind::Debug => EffortLevel::Medium,
        TaskKind::QuickFix => EffortLevel::Low,
    };
    match budget {
        BudgetTier::Low => base.down(),
        BudgetTier::Balanced => base,
        BudgetTier::High => base.up(),
    }
}

/// True when the snapshot marks this exact worker/model as having zero quota left.
fn candidate_exhausted(snapshot: &QuotaSnapshot, worker: &str, model: &str) -> bool {
    for provider in provider_names_for_worker(worker) {
        let Some(status) = snapshot.provider(provider) else {
            continue;
        };
        if let Some(info) = status
            .models
            .iter()
            .find(|info| model_keys_match(&info.id, model))
        {
            return info.remaining_pct == Some(0);
        }
        if status.models.is_empty() && status.windows.is_empty() {
            // Provider is configured but published no quota data; do not guess.
            continue;
        }
        if status.models.is_empty() {
            return status
                .windows
                .iter()
                .all(|window| window.remaining_pct == 0);
        }
        // The provider reports a catalog but not this model; assume it is usable
        // rather than silently hiding a valid candidate.
        return false;
    }
    false
}

/// Maps a worker name onto the provider entries used by [`QuotaSnapshot`].
fn provider_names_for_worker(worker: &str) -> &'static [&'static str] {
    match worker.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-oauth" | "claude_oauth" => &["claude"],
        "antigravity" | "gemini" => &["antigravity"],
        "agy" => &["agy", "antigravity"],
        "opencode" => &["opencode"],
        "codex" => &["codex"],
        _ => &[],
    }
}

/// Best-effort model identity match (`gemini-4.0-neon-tiered` ~ `gemini-4-neon-high`
/// is still a miss, but punctuation and case differences are not).
fn model_keys_match(left: &str, right: &str) -> bool {
    let left = model_key(left);
    let right = model_key(right);
    !left.is_empty()
        && !right.is_empty()
        && (left == right || left.contains(&right) || right.contains(&left))
}

fn model_key(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn normalize(prompt: &str) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut pending_space = false;
    for ch in prompt.chars() {
        // Rust lowercases the Turkish capital dotted I into "i" plus a combining
        // dot, which would break keyword matching, so fold it explicitly.
        let mapped = if ch == 'İ' { 'i' } else { ch };
        for lower in mapped.to_lowercase() {
            if lower.is_alphanumeric() {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                out.push(lower);
            } else {
                pending_space = true;
            }
        }
    }
    out
}

/// Prefix-matches single words; matches multi-word phrases verbatim.
fn matches_any(haystack: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| {
        if pattern.contains(' ') {
            haystack.contains(pattern)
        } else {
            haystack
                .split_whitespace()
                .any(|word| word.starts_with(pattern))
        }
    })
}

const QUICK_FIX_PATTERNS: &[&str] = &[
    "typo",
    "typos",
    "rename",
    "renaming",
    "lint",
    "fmt",
    "format",
    "formatting",
    "whitespace",
    "one-liner",
    "oneliner",
    "readme",
    "cosmetic",
    "trivial",
    "indentation",
    "tek satır",
    "tek satir",
    "küçük düzeltme",
    "kucuk duzeltme",
    "ufak düzeltme",
    "yazım hatası",
    "yazim hatasi",
    "yeniden adlandır",
    "yeniden adlandir",
    "biçimlendir",
    "bicimlendir",
    "girinti",
];

const REVIEW_PATTERNS: &[&str] = &[
    "review",
    "reviewing",
    "audit",
    "inspect",
    "critique",
    "feedback",
    "code review",
    "diff review",
    "security review",
    "incele",
    "inceleme",
    "denetle",
    "gözden geçir",
    "gozden gecir",
    "değerlendir",
    "degerlendir",
    "eleştir",
    "elestir",
    "kontrol et",
    "vet",
];

const DEBUG_PATTERNS: &[&str] = &[
    "bug",
    "error",
    "panic",
    "crash",
    "exception",
    "traceback",
    "stack trace",
    "debug",
    "failing",
    "failure",
    "broken",
    "regression",
    "flaky",
    "reproduce",
    "hang",
    "hangs",
    "assert",
    "hata",
    "hatayı",
    "hatayi",
    "çök",
    "cokuyor",
    "bozuk",
    "düzelt",
    "duzelt",
    "başarısız",
    "basarisiz",
    "çalışmıyor",
    "calismiyor",
    "ayıkla",
    "ayikla",
    "sorun gider",
    "regresyon",
];

const PLAN_PATTERNS: &[&str] = &[
    "plan",
    "planning",
    "planla",
    "design",
    "architecture",
    "architect",
    "spec",
    "specification",
    "roadmap",
    "strategy",
    "approach",
    "proposal",
    "break down",
    "task breakdown",
    "tasarım",
    "tasarim",
    "tasarla",
    "mimari",
    "strateji",
    "yaklaşım",
    "yaklasim",
    "öneri",
    "oneri",
    "nasıl yap",
    "nasil yap",
    "görevlere böl",
    "gorevlere bol",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{LocalWindowStats, ProviderQuotaStatus, QuotaWindow};

    fn request(task: TaskKind, budget: BudgetTier) -> RoutingRequest {
        RoutingRequest {
            task_kind: task,
            budget,
            pinned: None,
            quota: None,
            candidates: default_candidates(),
        }
    }

    fn exhausted_snapshot(provider: &str) -> QuotaSnapshot {
        QuotaSnapshot {
            fetched_at_ms: 0,
            providers: vec![ProviderQuotaStatus {
                provider: provider.to_owned(),
                windows: vec![QuotaWindow {
                    label: "5h".to_owned(),
                    used_pct: 100,
                    remaining_pct: 0,
                    reset_at: None,
                }],
                models: Vec::new(),
                summary: None,
                local_5h: LocalWindowStats::default(),
                local_7d: LocalWindowStats::default(),
                error: None,
            }],
        }
    }

    fn candidate(worker: &str, model: &str, tier: u8) -> RoutingCandidate {
        RoutingCandidate {
            worker: worker.to_owned(),
            model: model.to_owned(),
            input_cost_per_mtok: 1.0,
            output_cost_per_mtok: 2.0,
            quality_tier: tier,
        }
    }

    #[test]
    fn classifies_plan_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Plan the routing module and break it into tasks"),
            TaskKind::Plan
        );
        assert_eq!(
            classify_task_kind("Bu işi planla ve görevlere böl"),
            TaskKind::Plan
        );
        assert_eq!(
            classify_task_kind("Mimari yaklaşımı tasarla"),
            TaskKind::Plan
        );
    }

    #[test]
    fn classifies_review_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Review this diff for security issues"),
            TaskKind::Review
        );
        assert_eq!(
            classify_task_kind("Bu değişikliği gözden geçir"),
            TaskKind::Review
        );
        assert_eq!(
            classify_task_kind("İncele: hata yönetimi doğru mu?"),
            TaskKind::Review
        );
    }

    #[test]
    fn classifies_debug_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Tests are failing with a panic in the worker loop"),
            TaskKind::Debug
        );
        assert_eq!(
            classify_task_kind("Uygulama çöküyor, hatayı ayıkla"),
            TaskKind::Debug
        );
        assert_eq!(
            classify_task_kind("The build is broken after the refactor"),
            TaskKind::Debug
        );
    }

    #[test]
    fn classifies_quick_fix_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Fix the typo in README"),
            TaskKind::QuickFix
        );
        assert_eq!(
            classify_task_kind("README'deki yazım hatasını düzelt"),
            TaskKind::QuickFix
        );
        assert_eq!(
            classify_task_kind("Rename the variable and run the linter"),
            TaskKind::QuickFix
        );
    }

    #[test]
    fn classifies_implementation_as_the_default() {
        assert_eq!(
            classify_task_kind("Add a retry loop to the HTTP client"),
            TaskKind::Implement
        );
        assert_eq!(
            classify_task_kind("HTTP istemcisine yeniden deneme döngüsü ekle"),
            TaskKind::Implement
        );
        assert_eq!(classify_task_kind("   "), TaskKind::Implement);
        assert_eq!(classify_task_kind(""), TaskKind::Implement);
    }

    #[test]
    fn manual_pin_wins_even_when_provider_is_exhausted() {
        let mut req = request(TaskKind::Review, BudgetTier::High);
        req.quota = Some(exhausted_snapshot("claude"));
        req.pinned = Some(PinnedOverride {
            worker: Some("claude-oauth".to_owned()),
            model: Some("claude-opus-5-5".to_owned()),
            effort: Some(EffortLevel::High),
        });

        let rec = recommend_route(&req).expect("manual pin must always route");
        assert!(rec.respected_manual_pin);
        assert_eq!(rec.worker, "claude-oauth");
        assert_eq!(rec.model, "claude-opus-5-5");
        assert_eq!(rec.effort, EffortLevel::High);
        assert!(rec.reason.contains("manual pin"));
        assert!(rec.reason.contains("overridden"));
    }

    #[test]
    fn pinned_worker_keeps_worker_and_picks_its_best_model() {
        let mut req = request(TaskKind::Review, BudgetTier::High);
        req.pinned = Some(PinnedOverride {
            worker: Some("antigravity".to_owned()),
            ..PinnedOverride::default()
        });

        let rec = recommend_route(&req).expect("pinned worker should route");
        assert!(rec.respected_manual_pin);
        assert_eq!(rec.worker, "antigravity");
        assert_eq!(rec.model, "gemini-4-neon-high");
        assert_eq!(rec.effort, EffortLevel::High);
    }

    #[test]
    fn pinned_effort_overrides_scaled_effort_only() {
        let mut req = request(TaskKind::Review, BudgetTier::High);
        req.pinned = Some(PinnedOverride {
            effort: Some(EffortLevel::Low),
            ..PinnedOverride::default()
        });

        let rec = recommend_route(&req).expect("pinned effort should route");
        assert!(rec.respected_manual_pin);
        assert_eq!(rec.effort, EffortLevel::Low);
        assert_eq!(rec.worker, "claude-oauth");
        assert_eq!(rec.model, "claude-opus-5-5");
    }

    #[test]
    fn automatic_pick_does_not_claim_a_manual_pin() {
        let rec = recommend_route(&request(TaskKind::Implement, BudgetTier::Balanced))
            .expect("catalog should route");
        assert!(!rec.respected_manual_pin);
        assert!(!rec.reason.contains("manual pin"));
    }

    #[test]
    fn quota_exhaustion_falls_back_to_an_available_provider() {
        let mut req = request(TaskKind::Review, BudgetTier::High);
        req.quota = Some(exhausted_snapshot("claude"));

        let rec = recommend_route(&req).expect("antigravity remains available");
        assert_eq!(rec.worker, "antigravity");
        assert_eq!(rec.model, "gemini-4-neon-high");
        assert!(!rec.respected_manual_pin);
        assert!(rec
            .reason
            .contains("skipped 2 quota-exhausted candidate(s)"));
    }

    #[test]
    fn model_level_quota_exhaustion_skips_only_that_model() {
        let mut req = request(TaskKind::Review, BudgetTier::High);
        req.candidates = vec![
            candidate("antigravity", "gemini-4-neon-high", 4),
            candidate("antigravity", "gemini-3.8-flash", 2),
        ];
        req.quota = Some(QuotaSnapshot {
            fetched_at_ms: 0,
            providers: vec![ProviderQuotaStatus {
                provider: "antigravity".to_owned(),
                windows: Vec::new(),
                models: vec![
                    crate::quota::ModelQuotaInfo {
                        id: "gemini-4-neon-high".to_owned(),
                        display_name: None,
                        remaining_pct: Some(0),
                        reset_at: None,
                    },
                    crate::quota::ModelQuotaInfo {
                        id: "gemini-3.8-flash".to_owned(),
                        display_name: None,
                        remaining_pct: Some(55),
                        reset_at: None,
                    },
                ],
                summary: None,
                local_5h: LocalWindowStats::default(),
                local_7d: LocalWindowStats::default(),
                error: None,
            }],
        });

        let rec = recommend_route(&req).expect("flash still has quota");
        assert_eq!(rec.model, "gemini-3.8-flash");
        assert!(rec.reason.contains("quality floor relaxed"));
    }

    #[test]
    fn all_candidates_exhausted_returns_none() {
        let mut req = request(TaskKind::Implement, BudgetTier::Balanced);
        req.candidates = vec![
            candidate("claude-oauth", "claude-opus-5-5", 5),
            candidate("claude-oauth", "claude-sonnet-5-5", 4),
        ];
        req.quota = Some(exhausted_snapshot("claude"));

        assert_eq!(recommend_route(&req), None);
    }

    #[test]
    fn empty_candidate_list_returns_none() {
        let mut req = request(TaskKind::Plan, BudgetTier::High);
        req.candidates.clear();
        assert_eq!(recommend_route(&req), None);
    }

    #[test]
    fn budget_tiers_pick_cheapest_blended_and_strongest() {
        let low = recommend_route(&request(TaskKind::Implement, BudgetTier::Low))
            .expect("low budget route");
        assert_eq!(low.model, "deepseek-v4.1-flash");

        let balanced = recommend_route(&request(TaskKind::Implement, BudgetTier::Balanced))
            .expect("balanced budget route");
        assert_eq!(balanced.model, "gemini-4-neon-high");

        let high = recommend_route(&request(TaskKind::Implement, BudgetTier::High))
            .expect("high budget route");
        assert_eq!(high.model, "claude-opus-5-5");
    }

    #[test]
    fn low_budget_never_picks_the_weakest_model_for_complex_work() {
        let rec =
            recommend_route(&request(TaskKind::Review, BudgetTier::Low)).expect("review route");
        assert!(rec.model != "qwen3-coder-30b");
        assert!(rec.model != "deepseek-v4.1-flash");
        assert_eq!(rec.model, "gemini-4-neon-high");
    }

    #[test]
    fn effort_scales_with_task_kind_and_budget() {
        let quick_low = recommend_route(&request(TaskKind::QuickFix, BudgetTier::Low))
            .expect("quick fix route");
        assert_eq!(quick_low.effort, EffortLevel::Low);

        let quick_high = recommend_route(&request(TaskKind::QuickFix, BudgetTier::High))
            .expect("quick fix route");
        assert_eq!(quick_high.effort, EffortLevel::Medium);

        let plan_low =
            recommend_route(&request(TaskKind::Plan, BudgetTier::Low)).expect("plan route");
        assert_eq!(plan_low.effort, EffortLevel::Medium);

        let plan_high =
            recommend_route(&request(TaskKind::Plan, BudgetTier::High)).expect("plan route");
        assert_eq!(plan_high.effort, EffortLevel::High);
    }

    #[test]
    fn recommendation_round_trips_through_json() {
        let rec =
            recommend_route(&request(TaskKind::Debug, BudgetTier::Balanced)).expect("debug route");
        let encoded = serde_json::to_string(&rec).expect("serialize recommendation");
        let decoded: RoutingRecommendation =
            serde_json::from_str(&encoded).expect("deserialize recommendation");
        assert_eq!(rec, decoded);

        let kind = serde_json::to_string(&TaskKind::QuickFix).expect("serialize task kind");
        assert_eq!(kind, "\"quick_fix\"");
        let effort = serde_json::to_string(&EffortLevel::High).expect("serialize effort");
        assert_eq!(effort, "\"high\"");
    }
}
