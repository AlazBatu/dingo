//! Project configuration (`.dingo/config.toml`) and runtime data path resolution.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::adapter::ProviderId;
use crate::model_catalog::ModelInfo;
use crate::permissions::PermissionMode;
use crate::sandbox::{SandboxMode, SandboxNetwork};

const DEFAULT_HUNTER_ROLE: &str = r#"---
name: hunter
description: Implements the assigned task cleanly inside the workspace and ensures tests pass.
---

You are the Hunter agent. Make focused, minimal changes that satisfy the prompt and verify your edits with tests before finishing.
"#;

const DEFAULT_WATCHDOG_ROLE: &str = r#"---
name: watchdog
description: Independently reviews diffs and verification results before merge.
---

You are the Watchdog agent. Inspect the changes for correctness, edge cases, regressions, and adherence to project conventions.
"#;

/// Errors returned when loading configuration or resolving runtime directories.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error while accessing configuration: {0}")]
    Io(#[from] std::io::Error),

    #[error("project already initialized at {0} (pass --force to overwrite)")]
    AlreadyInitialized(PathBuf),

    #[error("failed to parse TOML configuration: {0}")]
    TomlParse(String),

    #[error("cannot use your settings in {}: {reason}\nDingo starts no run without the safety rules in this file; only the user should change it", path.display())]
    UserSettings { path: PathBuf, reason: String },

    #[error("cannot resolve runtime data directory: neither DINGO_HOME nor HOME is set")]
    MissingHomeDir,

    #[error("invalid role name '{0}': use ASCII letters, digits, '-' or '_'")]
    InvalidRoleName(String),

    #[error("role '{0}' not found in .dingo/roles or ~/.dingo/roles")]
    RoleNotFound(String),

    #[error("role '{0}' already exists at {1} (use `dingo roles edit {0}` or --force)")]
    RoleAlreadyExists(String, PathBuf),

    #[error("invalid permission profile '{0}'; expected 'read-only' or 'write'")]
    InvalidPermissionProfile(String),

    #[error("invalid soul name '{0}': use ASCII letters, digits, '-' or '_'")]
    InvalidSoulName(String),
}

const MAX_PROJECT_CONTEXT_BYTES: usize = 16 * 1024;
const PROJECT_CONTEXT_FILES: [&str; 3] = ["AGENTS.md", "CLAUDE.md", ".dingo/CONTEXT.md"];

fn default_max_tool_calls() -> u32 {
    80
}

fn default_context_window_tokens() -> u64 {
    200_000
}

fn default_auto_compact_threshold_pct() -> u8 {
    80
}

fn default_max_parallel() -> usize {
    16
}

fn default_max_concurrent_runs() -> usize {
    8
}

/// Only for an agent that goes round in circles: one that hangs is stopped by the idle limit.
fn default_agent_wall_secs() -> u64 {
    4 * 3600
}

fn default_agent_idle_secs() -> u64 {
    900
}

fn default_verify_secs() -> u64 {
    300
}

fn default_setup_secs() -> u64 {
    600
}

fn default_hook_secs() -> u64 {
    60
}

fn default_mcp_secs() -> u64 {
    30
}

fn default_http_connect_secs() -> u64 {
    10
}

fn default_http_read_secs() -> u64 {
    300
}

/// Configurable subprocess and HTTP timeouts under `[timeouts]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutsConfig {
    #[serde(default = "default_agent_wall_secs")]
    pub agent_wall_secs: u64,
    #[serde(default = "default_agent_idle_secs")]
    pub agent_idle_secs: u64,
    #[serde(default = "default_verify_secs")]
    pub verify_secs: u64,
    /// For the `[worktree] setup` command.
    #[serde(default = "default_setup_secs")]
    pub setup_secs: u64,
    #[serde(default = "default_hook_secs")]
    pub hook_secs: u64,
    #[serde(default = "default_mcp_secs")]
    pub mcp_secs: u64,
    #[serde(default = "default_http_connect_secs")]
    pub http_connect_secs: u64,
    #[serde(default = "default_http_read_secs")]
    pub http_read_secs: u64,
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            agent_wall_secs: default_agent_wall_secs(),
            agent_idle_secs: default_agent_idle_secs(),
            verify_secs: default_verify_secs(),
            setup_secs: default_setup_secs(),
            hook_secs: default_hook_secs(),
            mcp_secs: default_mcp_secs(),
            http_connect_secs: default_http_connect_secs(),
            http_read_secs: default_http_read_secs(),
        }
    }
}

/// Returns the known context window size (in tokens) for `model`, falling back to `fallback_default`.
pub fn context_window_for_model(model: &str, fallback_default: u64) -> u64 {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return fallback_default;
    }

    if lower.contains("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
    {
        if lower.contains("[1m]") || lower.contains("-1m") || lower.ends_with("1m") {
            return 1_000_000;
        }
        return 200_000;
    }

    if lower.contains("gemini-2")
        || lower.contains("gemini-3")
        || lower.contains("gemini-4")
        || lower.contains("gemini 2")
        || lower.contains("gemini 3")
        || lower.contains("gemini 4")
        || lower.contains("neon")
    {
        return 1_000_000;
    }

    if lower.contains("gpt-6") {
        return 1_000_000;
    }

    if lower.contains("gpt-5")
        || lower.contains("codex")
        || lower.starts_with("o3")
        || lower.contains("/o3")
        || lower.contains("-o3")
        || lower.starts_with("o4")
        || lower.contains("/o4")
        || lower.contains("-o4")
    {
        return 200_000;
    }

    if lower.contains("deepseek") {
        if lower.contains("deepseek-v4") || lower.contains("deepseek-flash") {
            return 1_000_000;
        }
        return 128_000;
    }

    fallback_default
}

#[derive(Debug, Default)]
struct ModelLimitsCatalog {
    /// Lowercased `provider/model` keys.
    info: HashMap<String, ModelInfo>,
    qualified: HashMap<String, u64>,
    bare: HashMap<String, (u8, u64)>,
    variants: ModelVariantsCatalog,
}

#[derive(Debug, Default)]
struct ModelVariantsCatalog {
    /// Lowercased `provider/model` keys (model key, model id, and canonical id) to effort variants.
    qualified: HashMap<String, Vec<String>>,
    /// Lowercased bare model key/id/canonical id to `(provider rank, provider id, variants)`.
    bare: HashMap<String, (u8, String, Vec<String>)>,
}

impl ModelVariantsCatalog {
    fn lookup(&self, model: &str) -> Option<Vec<String>> {
        let lower = model.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        if let Some(variants) = self.qualified.get(&lower) {
            return Some(variants.clone());
        }
        if let Some((provider, model_part)) = lower.split_once('/') {
            for alias in opencode_provider_aliases(provider) {
                if let Some(variants) = self.qualified.get(&format!("{alias}/{model_part}")) {
                    return Some(variants.clone());
                }
            }
            if let Some(variants) = self.lookup_bare(model_part) {
                return Some(variants);
            }
        }
        self.lookup_bare(&lower)
    }

    fn lookup_bare(&self, key: &str) -> Option<Vec<String>> {
        self.bare.get(key).map(|(_, _, variants)| variants.clone())
    }
}

struct CachedModelLimits {
    path: PathBuf,
    mtime: Option<SystemTime>,
    catalog: ModelLimitsCatalog,
}

fn model_limits_cache() -> &'static Mutex<Option<CachedModelLimits>> {
    static CACHE: OnceLock<Mutex<Option<CachedModelLimits>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn provider_rank(provider: &str) -> u8 {
    match provider {
        "anthropic" | "openai" | "google" | "deepseek" => 3,
        "opencode-go" | "opencode" => 2,
        "openrouter" => 1,
        _ => 0,
    }
}

fn opencode_provider_aliases(provider: &str) -> Vec<&str> {
    let mut aliases = vec![provider];
    match provider {
        "opencode" => aliases.push("opencode-go"),
        "opencode-go" => aliases.push("opencode"),
        _ => {}
    }
    aliases
}

fn opencode_effort_variants(meta: &serde_json::Value) -> Vec<String> {
    let mut variants = Vec::new();
    let Some(options) = meta.get("reasoning_options").and_then(|v| v.as_array()) else {
        return variants;
    };
    for option in options {
        if option.get("type").and_then(|v| v.as_str()) != Some("effort") {
            continue;
        }
        let Some(values) = option.get("values").and_then(|v| v.as_array()) else {
            continue;
        };
        for value in values {
            let Some(raw) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let lower = raw.to_ascii_lowercase();
            if !variants.iter().any(|existing| existing == &lower) {
                variants.push(lower);
            }
        }
    }
    variants
}

fn record_opencode_variants(
    catalog: &mut ModelVariantsCatalog,
    prov_lower: &str,
    rank: u8,
    keys: &[String],
    variants: &[String],
) {
    for key in keys {
        catalog
            .qualified
            .insert(format!("{prov_lower}/{key}"), variants.to_vec());
        let replace = match catalog.bare.get(key) {
            None => true,
            Some((existing_rank, existing_provider, _)) => {
                rank > *existing_rank
                    || (rank == *existing_rank && prov_lower < existing_provider.as_str())
            }
        };
        if replace {
            catalog.bare.insert(
                key.clone(),
                (rank, prov_lower.to_owned(), variants.to_vec()),
            );
        }
    }
}

fn parse_models_dev_catalog(raw: &str) -> ModelLimitsCatalog {
    let mut catalog = ModelLimitsCatalog::default();
    let Ok(serde_json::Value::Object(providers)) = serde_json::from_str::<serde_json::Value>(raw)
    else {
        return catalog;
    };
    for (prov_id, prov_val) in providers {
        let Some(models) = prov_val.get("models").and_then(|v| v.as_object()) else {
            continue;
        };
        let prov_lower = prov_id.trim().to_ascii_lowercase();
        let rank = provider_rank(&prov_lower);
        for (model_id, meta) in models {
            let limit = meta.get("limit");
            let ctx = limit
                .and_then(|l| l.get("context").or_else(|| l.get("input")))
                .and_then(|v| v.as_u64())
                .filter(|&n| n >= 4_096);
            let bare_lower = model_id.trim().to_ascii_lowercase();
            if bare_lower.is_empty() {
                continue;
            }
            let variants = opencode_effort_variants(meta);
            catalog.info.insert(
                format!("{prov_lower}/{bare_lower}"),
                ModelInfo {
                    name: meta["name"].as_str().map(ToOwned::to_owned),
                    context: ctx,
                    input: meta["cost"]["input"].as_f64(),
                    output: meta["cost"]["output"].as_f64(),
                    cache_read: meta["cost"]["cache_read"].as_f64(),
                    cache_write: meta["cost"]["cache_write"].as_f64(),
                    default_effort: None,
                    efforts: (!variants.is_empty()).then(|| variants.clone()),
                },
            );
            let mut variant_keys = vec![bare_lower.clone()];
            for alias in [
                meta.get("id").and_then(|v| v.as_str()),
                meta.get("canonical_model_id").and_then(|v| v.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .filter(|k| !k.is_empty())
            {
                if !variant_keys.contains(&alias) {
                    variant_keys.push(alias);
                }
            }
            record_opencode_variants(
                &mut catalog.variants,
                &prov_lower,
                rank,
                &variant_keys,
                &variants,
            );
            let Some(ctx) = ctx else {
                continue;
            };
            catalog
                .qualified
                .insert(format!("{prov_lower}/{bare_lower}"), ctx);
            match catalog.bare.get(&bare_lower).copied() {
                Some((existing_rank, existing_ctx))
                    if existing_rank > rank || (existing_rank == rank && existing_ctx >= ctx) => {}
                _ => {
                    catalog.bare.insert(bare_lower, (rank, ctx));
                }
            }
        }
    }
    catalog
}

fn lookup_context_window_in_catalog(model: &str, catalog: &ModelLimitsCatalog) -> Option<u64> {
    let cleaned = model
        .split('#')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return None;
    }
    if let Some(&ctx) = catalog.qualified.get(&cleaned) {
        return Some(ctx);
    }
    let bare = cleaned.rsplit('/').next().unwrap_or(&cleaned);
    if let Some(&(_, ctx)) = catalog.bare.get(bare) {
        return Some(ctx);
    }
    let mut best: Option<(usize, u64)> = None;
    for (key, &(_, ctx)) in &catalog.bare {
        if key.len() >= 6 && bare.starts_with(key.as_str()) {
            let next_byte = bare.as_bytes().get(key.len()).copied();
            if matches!(next_byte, Some(b'-') | Some(b':') | Some(b'@'))
                && match best {
                    None => true,
                    Some((best_len, _)) => key.len() > best_len,
                }
            {
                best = Some((key.len(), ctx));
            }
        }
    }
    best.map(|(_, ctx)| ctx)
}

fn ensure_cached_model_catalog<'a>(
    guard: &'a mut Option<CachedModelLimits>,
    home: &Path,
) -> Option<&'a CachedModelLimits> {
    let path = home.join(".cache").join("opencode").join("models.json");
    let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
    let needs_reload = match guard.as_ref() {
        Some(cached) => cached.path != path || cached.mtime != mtime,
        None => true,
    };
    if needs_reload {
        let Ok(raw) = crate::sandbox::read_text(&path) else {
            *guard = None;
            return None;
        };
        let catalog = parse_models_dev_catalog(&raw);
        *guard = Some(CachedModelLimits {
            path,
            mtime,
            catalog,
        });
    }
    guard.as_ref()
}

/// Context window of the closest cached models.dev entry for `model`.
pub(crate) fn load_cached_model_limits(home: &Path, model: &str) -> Option<u64> {
    let mut guard = model_limits_cache().lock().ok()?;
    let cached = ensure_cached_model_catalog(&mut guard, home)?;
    lookup_context_window_in_catalog(model, &cached.catalog)
}

/// models.dev facts for an exact `provider/model` id, ignoring an OpenCode `#variant`.
pub(crate) fn models_dev_info_with_home(home: &Path, qualified: &str) -> Option<ModelInfo> {
    let mut guard = model_limits_cache().lock().ok()?;
    let info = &ensure_cached_model_catalog(&mut guard, home)?.catalog.info;
    let id = qualified.split('#').next()?.trim().to_ascii_lowercase();
    let (provider, model) = id.split_once('/')?;
    opencode_provider_aliases(provider)
        .into_iter()
        .find_map(|alias| info.get(&format!("{alias}/{model}")).cloned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpencodeVariantLookup {
    Supported(Vec<String>),
    NoVariants,
    Unknown,
}

fn load_cached_opencode_variants(home: Option<&Path>, model: &str) -> OpencodeVariantLookup {
    let Some(home) = home else {
        return OpencodeVariantLookup::Unknown;
    };
    let Ok(mut guard) = model_limits_cache().lock() else {
        return OpencodeVariantLookup::Unknown;
    };
    let Some(cached) = ensure_cached_model_catalog(&mut guard, home) else {
        return OpencodeVariantLookup::Unknown;
    };
    match cached.catalog.variants.lookup(model) {
        Some(variants) if !variants.is_empty() => OpencodeVariantLookup::Supported(variants),
        Some(_) => OpencodeVariantLookup::NoVariants,
        None => OpencodeVariantLookup::Unknown,
    }
}

/// Resolved `opencode run --model` argument plus any warning explaining a variant adjustment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpencodeVariantResolution {
    /// Full `--model` value, including `#variant` only when the variant is supported or explicit.
    pub model_arg: String,
    /// Variant id actually selected (also populated for an explicit `#variant`).
    pub variant: Option<String>,
    /// Human-readable warning when the requested effort was adjusted or dropped.
    pub warning: Option<String>,
}

fn opencode_variant_rank(variant: &str) -> Option<u8> {
    match variant.trim().to_ascii_lowercase().as_str() {
        "none" => Some(0),
        "minimal" => Some(1),
        "low" => Some(2),
        "medium" => Some(3),
        "high" => Some(4),
        "xhigh" => Some(5),
        "max" => Some(6),
        _ => None,
    }
}

fn choose_supported_opencode_variant(requested: &str, supported: &[String]) -> Option<String> {
    if let Some(exact) = supported
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(requested))
    {
        return Some(exact.clone());
    }
    let requested_rank = opencode_variant_rank(requested)?;
    let mut best: Option<(u8, u8, &String)> = None;
    for candidate in supported {
        let Some(rank) = opencode_variant_rank(candidate) else {
            continue;
        };
        let distance = rank.abs_diff(requested_rank);
        let better = match best {
            None => true,
            Some((best_distance, best_rank, _)) => {
                distance < best_distance || (distance == best_distance && rank > best_rank)
            }
        };
        if better {
            best = Some((distance, rank, candidate));
        }
    }
    best.map(|(_, _, candidate)| candidate.clone())
}

/// Resolves the OpenCode `--model` argument for `model` and `effort` against the cached
/// `~/.cache/opencode/models.json` `reasoning_options` capability metadata.
pub fn resolve_opencode_variant(
    model: &str,
    effort: Option<EffortLevel>,
) -> OpencodeVariantResolution {
    let home = user_home_dir();
    resolve_opencode_variant_with_home(home.as_deref(), model, effort)
}

/// Deterministic variant of [`resolve_opencode_variant`] accepting an explicit home directory.
pub fn resolve_opencode_variant_with_home(
    home: Option<&Path>,
    model: &str,
    effort: Option<EffortLevel>,
) -> OpencodeVariantResolution {
    let trimmed = model.trim();
    if let Some((_, explicit)) = trimmed.split_once('#') {
        let explicit = explicit.trim();
        return OpencodeVariantResolution {
            model_arg: trimmed.to_owned(),
            variant: (!explicit.is_empty()).then(|| explicit.to_owned()),
            warning: None,
        };
    }
    let Some(level) = effort else {
        return OpencodeVariantResolution {
            model_arg: trimmed.to_owned(),
            variant: None,
            warning: None,
        };
    };
    let requested = crate::adapter::opencode_variant(Some(level)).unwrap_or(level.as_str());
    match load_cached_opencode_variants(home, trimmed) {
        OpencodeVariantLookup::Supported(supported) => {
            if let Some(chosen) = choose_supported_opencode_variant(requested, &supported) {
                let warning = if chosen.eq_ignore_ascii_case(requested) {
                    None
                } else {
                    Some(format!(
                        "{trimmed} has no {level} effort, so {chosen} is used. It offers {}.",
                        supported.join(", ")
                    ))
                };
                OpencodeVariantResolution {
                    model_arg: format!("{trimmed}#{chosen}"),
                    variant: Some(chosen),
                    warning,
                }
            } else {
                OpencodeVariantResolution {
                    model_arg: trimmed.to_owned(),
                    variant: None,
                    warning: Some(format!(
                        "OpenCode model '{trimmed}' has no usable reasoning variant for effort '{level}' (supported: {}); running without a model variant",
                        supported.join(", ")
                    )),
                }
            }
        }
        OpencodeVariantLookup::NoVariants => OpencodeVariantResolution {
            model_arg: trimmed.to_owned(),
            variant: None,
            warning: Some(format!(
                "OpenCode model '{trimmed}' exposes no effort variants; ignoring effort '{level}' and running without a model variant"
            )),
        },
        OpencodeVariantLookup::Unknown => OpencodeVariantResolution {
            model_arg: trimmed.to_owned(),
            variant: None,
            warning: Some(format!(
                "cannot verify OpenCode variant '{requested}' for model '{trimmed}': cached model metadata is missing or does not list this model; running without a model variant (effort '{level}' not applied)"
            )),
        },
    }
}

/// Resolves the active context window for `model` using live local model metadata caches
/// (`~/.cache/opencode/models.json`) before falling back to [`context_window_for_model`].
pub fn resolve_context_window_for_model(model: &str, fallback_default: u64) -> u64 {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return fallback_default;
    }
    if let Some(home) = user_home_dir() {
        if let Some(ctx) = load_cached_model_limits(&home, trimmed) {
            return ctx;
        }
    }
    context_window_for_model(trimmed, fallback_default)
}

/// Resolves a CLI provider's currently configured default model from its local config/state.
pub fn resolve_provider_default_model(kind: ProviderId) -> Option<String> {
    let home = user_home_dir()?;
    resolve_provider_default_model_with_home(kind, &home)
}

/// Deterministic variant of [`resolve_provider_default_model`] accepting an explicit `home` path.
pub fn resolve_provider_default_model_with_home(kind: ProviderId, home: &Path) -> Option<String> {
    match kind {
        ProviderId::OPENCODE => {
            for name in ["opencode.json", "opencode.jsonc"] {
                let cfg_path = home.join(".config").join("opencode").join(name);
                if let Ok(raw) = crate::sandbox::read_text(cfg_path) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(m) = val
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return Some(m.to_owned());
                        }
                    }
                }
            }
            let state_path = home
                .join(".local")
                .join("state")
                .join("opencode")
                .join("model.json");
            let raw = crate::sandbox::read_text(state_path).ok()?;
            let val = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
            let first = val.get("recent")?.as_array()?.first()?;
            let provider = first.get("providerID")?.as_str()?.trim();
            let model = first.get("modelID")?.as_str()?.trim();
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            Some(format!("{provider}/{model}"))
        }
        ProviderId::CODEX => {
            let raw = crate::sandbox::read_text(home.join(".codex").join("config.toml")).ok()?;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    break;
                }
                let Some(rest) = trimmed.strip_prefix("model") else {
                    continue;
                };
                let rest = rest.trim_start();
                let Some(val) = rest.strip_prefix('=') else {
                    continue;
                };
                let val = val.trim();
                let extracted = if let Some(inner) = val.strip_prefix('"') {
                    inner.split('"').next()
                } else if let Some(inner) = val.strip_prefix('\'') {
                    inner.split('\'').next()
                } else {
                    val.split('#').next().map(str::trim)
                };
                if let Some(m) = extracted.map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(m.to_owned());
                }
            }
            None
        }
        _ => None,
    }
}

/// Clamps auto-compact threshold percentage into the safe `10..=95` range.
pub fn clamp_auto_compact_threshold_pct(pct: u8) -> u8 {
    pct.clamp(10, 95)
}

fn default_mcp_tool_token_threshold() -> usize {
    2000
}

/// Reasoning / thinking effort level for supported backends (`/effort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Low,
    #[default]
    Medium,
    High,
    XHigh,
}

impl EffortLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    /// Suggested thinking token budget for API providers supporting explicit budgets.
    pub const fn thinking_budget_tokens(self) -> u32 {
        match self {
            Self::Low => 2048,
            Self::Medium => 8192,
            Self::High => 16_384,
            Self::XHigh => 32_768,
        }
    }
}

impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EffortLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "fast" => Ok(Self::Low),
            "medium" | "med" | "default" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "max" | "ultra" => Ok(Self::XHigh),
            other => Err(format!(
                "invalid effort level '{other}'; expected one of: low, medium, high, xhigh"
            )),
        }
    }
}

/// Optional per-role provider/model override defined under `[roles.<name>]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoleModelConfig {
    #[serde(deserialize_with = "crate::providers::read_stored_choice")]
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
}

/// Loads persisted live role routing overrides from `<data_dir>/role-routing.json`.
///
/// Missing or invalid files are treated as no overrides so callers can safely fall back to
/// project configuration. Keys are normalized to canonical lowercase Pack role IDs, with
/// an entry already in that form taking precedence.
pub fn load_persisted_role_overrides(data_dir: &Path) -> HashMap<String, RoleModelConfig> {
    let path = data_dir.join("role-routing.json");
    let Ok(raw) = crate::sandbox::read_text(path) else {
        return HashMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<HashMap<String, RoleModelConfig>>(&raw) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    let mut canonical_entries = Vec::new();
    for (k, v) in parsed {
        let lower = k.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        let canonical = crate::role_id_for_name(&lower).to_ascii_lowercase();
        if lower == canonical {
            canonical_entries.push((canonical, v));
        } else {
            out.entry(canonical).or_insert(v);
        }
    }
    for (canonical, v) in canonical_entries {
        out.insert(canonical, v);
    }
    out
}

/// Resolves `(agent, optional_model)` for `role_name`, merging project/role-file config with
/// persisted or live role routing overrides.
///
/// Precedence: live `overrides[role]` > `[roles.<name>]` > role markdown frontmatter >
/// `[defaults]`. A provider-only override clears an inherited model; an explicit model override
/// (including a blank value, which clears it) always wins.
pub fn resolve_role_with_overrides(
    config: &ProjectConfig,
    project_root: &Path,
    overrides: &HashMap<String, RoleModelConfig>,
    role_name: &str,
) -> (ProviderId, Option<String>) {
    let canonical = crate::role_id_for_name(role_name).to_ascii_lowercase();
    let (mut active_provider, mut active_model) =
        config.resolve_role_with_file(project_root, &canonical);
    let override_cfg = overrides.get(&canonical);
    if let Some(ov) = override_cfg {
        if let Some(w) = ov.provider {
            if w != active_provider && ov.model.is_none() {
                active_model = None;
            }
            active_provider = w;
        }
        if let Some(ref m) = ov.model {
            let trimmed = m.trim();
            active_model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        }
    }
    (active_provider, active_model)
}

/// Effort configured for `role_name` in `project_root`'s `.dingo/config.toml`
/// (`[roles.<name>].effort`, then `[defaults].effort`); `None` when unset or unreadable.
pub fn effort_for_role(project_root: &Path, role_name: &str) -> Option<EffortLevel> {
    ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .and_then(|cfg| cfg.resolve_effort(role_name))
}

/// Resolves the effort for `role_name` including live (daemon) overrides, most specific first:
/// a live per-role override, then the global live `/effort` override, then `.dingo/config.toml`
/// (`[roles.<name>].effort`, `[defaults].effort`). `None` leaves the backend default in place.
pub fn resolve_effort_with_overrides(
    config: &ProjectConfig,
    role_overrides: &std::collections::HashMap<String, RoleModelConfig>,
    live: Option<EffortLevel>,
    role_name: &str,
) -> Option<EffortLevel> {
    let canonical = crate::role_id_for_name(role_name).to_ascii_lowercase();
    role_overrides
        .get(&canonical)
        .and_then(|ov| ov.effort)
        .or(live)
        .or_else(|| config.resolve_effort(&canonical))
}

/// Optional lifecycle hooks and diagnostics configured under `[hooks]` in `.dingo/config.toml`.
/// They run shell commands, so a repo's entries apply only once the user approves the file;
/// read them through [`ProjectConfig::load_for_run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HooksConfig {
    pub post_edit: Vec<String>,
    pub on_finish: Vec<String>,
    pub diagnostics: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_memory_inject_limit() -> usize {
    12
}

fn default_wiki_dir() -> String {
    "docs/wiki".to_owned()
}

/// Optional persistent project memory settings under `[memory]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_capture: bool,
    #[serde(default)]
    pub sync_now_md: bool,
    #[serde(default = "default_memory_inject_limit")]
    pub inject_limit: usize,
    /// Character budget for curated (`non-handoff`) project memories saved via `memory_save`.
    /// When exceeded, `memory_save` returns an overflow error prompting consolidation instead
    /// of silently truncating. Set to `0` to disable the cap.
    #[serde(default = "default_memory_curated_budget_chars")]
    pub curated_budget_chars: usize,
}

fn default_memory_curated_budget_chars() -> usize {
    6_000
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_capture: true,
            sync_now_md: false,
            inject_limit: default_memory_inject_limit(),
            curated_budget_chars: default_memory_curated_budget_chars(),
        }
    }
}

/// Optional structured project wiki / docs layout settings under `[docs]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_wiki_dir")]
    pub wiki_dir: String,
    #[serde(default = "default_true")]
    pub auto_gate: bool,
    #[serde(default = "default_true")]
    pub install_git_hook: bool,
}

impl Default for DocsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wiki_dir: default_wiki_dir(),
            auto_gate: true,
            install_git_hook: true,
        }
    }
}

/// Built-in roles that always exist even without a role markdown file.
pub const BUILTIN_ROLE_NAMES: &[&str] = &["alpha", "hunter", "watchdog", "scout", "adviser"];

/// Permission profile declared in role frontmatter (`permission: read-only|write`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RolePermissionProfile {
    ReadOnly,
    Write,
}

impl RolePermissionProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Write => "write",
        }
    }

    /// Maps the role profile onto the runtime permission mode.
    pub const fn permission_mode(self) -> crate::permissions::PermissionMode {
        match self {
            Self::ReadOnly => crate::permissions::PermissionMode::ReadOnly,
            Self::Write => crate::permissions::PermissionMode::Auto,
        }
    }
}

impl std::fmt::Display for RolePermissionProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RolePermissionProfile {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "read_only" | "read" => Ok(Self::ReadOnly),
            "write" | "write-access" | "write_access" | "full" => Ok(Self::Write),
            other => Err(ConfigError::InvalidPermissionProfile(other.to_owned())),
        }
    }
}

/// Parsed YAML frontmatter of `.dingo/roles/<name>.md`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoleFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    pub instructions: Option<String>,
    pub skills: Vec<String>,
    pub default_soul: Option<String>,
    pub permission: Option<RolePermissionProfile>,
}

/// Full editable role definition used by `roles create|edit` and by tests.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoleDefinition {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    pub skills: Vec<String>,
    pub default_soul: Option<String>,
    pub permission: Option<RolePermissionProfile>,
}

impl RoleDefinition {
    /// Loads a role definition from project/global role markdown by name.
    pub fn load(project_root: &Path, role_name: &str) -> Option<Self> {
        let valid = validate_role_name(role_name).ok()?;
        let summary = load_role_summary(project_root, &valid)?;
        let raw = crate::sandbox::read_text(&summary.path).ok()?;
        let fm = parse_role_frontmatter(&raw);
        let body = strip_markdown_frontmatter(&raw).trim();
        let instructions = if !body.is_empty() {
            body.to_owned()
        } else {
            fm.instructions.unwrap_or_default()
        };
        Some(Self {
            name: fm.name.unwrap_or_else(|| summary.name.clone()),
            description: fm.description.unwrap_or(summary.description),
            instructions,
            provider: fm.provider,
            model: fm.model,
            skills: fm.skills,
            default_soul: fm.default_soul,
            permission: fm.permission,
        })
    }
}

/// Metadata summary for a discovered agent role markdown definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSummary {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub default_soul: Option<String>,
    #[serde(default)]
    pub permission: Option<RolePermissionProfile>,
}

/// Shareable project configuration stored in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectConfig {
    pub defaults: DefaultsConfig,
    pub verify: VerifyConfig,
    pub worktree: WorktreeConfig,
    #[serde(default)]
    pub roles: BTreeMap<String, RoleModelConfig>,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub docs: DocsConfig,
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
}

fn default_idle_learn() -> bool {
    true
}

fn default_idle_after_hours() -> u64 {
    6
}

fn default_idle_explore_limit() -> usize {
    10
}

/// Optional per-project skill prioritization, exclusion, and idle learning settings
/// under `[skills]` in `.dingo/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// Ordered list of skill names prioritized and highlighted in the system prompt.
    pub pinned: Vec<String>,
    /// Skill names excluded from the system prompt catalog for this project.
    pub disabled: Vec<String>,
    /// Lets the daemon scan this project's idle sessions for skill candidates, at most
    /// once a day.
    #[serde(default = "default_idle_learn")]
    pub idle_learn: bool,
    /// Hours a session must be unchanged before it is scanned. The daemon also waits until
    /// every session in the project has been unchanged this long.
    #[serde(default = "default_idle_after_hours")]
    pub idle_after_hours: u64,
    /// Maximum number of idle sessions scanned per idle explore pass.
    #[serde(default = "default_idle_explore_limit")]
    pub idle_explore_limit: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            pinned: Vec::new(),
            disabled: Vec::new(),
            idle_learn: default_idle_learn(),
            idle_after_hours: default_idle_after_hours(),
            idle_explore_limit: default_idle_explore_limit(),
        }
    }
}

impl ProjectConfig {
    /// Resolves `(agent, optional_model)` for `role_name`, merging `[roles.<name>]` over defaults.
    /// Checks the canonical Pack role ID first, then falls back to its legacy config alias.
    pub fn resolve_role(&self, role_name: &str) -> (ProviderId, Option<String>) {
        let canonical = crate::role_id_for_name(role_name);
        // Only when it is needed: the default may ask the installed CLIs for their login.
        let fallback_provider = || {
            if canonical == "watchdog" {
                self.defaults.watchdog()
            } else {
                self.defaults.provider()
            }
        };

        let Some(cfg) = self.roles.get(&canonical) else {
            return (fallback_provider(), None);
        };

        let provider = cfg.provider.unwrap_or_else(fallback_provider);
        let model = cfg
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        (provider, model)
    }

    /// Like [`resolve_role`](Self::resolve_role) but also honors the `provider:` / `model:`
    /// frontmatter of the role's markdown file (`.dingo/roles/<name>.md`).
    ///
    /// Precedence: `[roles.<name>]` in `config.toml`, then the role file, then `[defaults]`.
    pub fn resolve_role_with_file(
        &self,
        project_root: &Path,
        role_name: &str,
    ) -> (ProviderId, Option<String>) {
        let canonical = crate::role_id_for_name(role_name);
        let (mut provider, mut model) = self.resolve_role(&canonical);
        let has_config_entry = self.roles.contains_key(&canonical);
        if !has_config_entry {
            if let Some(md) = load_role_summary(project_root, &canonical) {
                if let Some(w) = md.provider {
                    provider = w;
                }
                if md.model.is_some() {
                    model = md.model;
                }
            }
        }
        (provider, model)
    }

    /// Resolves the configured reasoning effort for `role_name`: `[roles.<name>].effort`
    /// wins over `[defaults].effort`. `None` leaves the backend's own default in place.
    /// A live `/effort` or `--effort` override still beats this; see [`resolve_effort_with_overrides`].
    pub fn resolve_effort(&self, role_name: &str) -> Option<EffortLevel> {
        let canonical = crate::role_id_for_name(role_name);
        self.roles
            .get(&canonical)
            .and_then(|cfg| cfg.effort)
            .or(self.defaults.effort)
    }

    /// Returns the configured default workflow name, falling back to built-in `"egm"`.
    pub fn default_workflow_name(&self) -> &str {
        self.defaults
            .default_workflow
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("egm")
    }
}

/// What a session uses when nobody chose: the first program in the list of
/// [`crate::providers`] with a login, else
/// the first that is installed. An API key costs money per request, so it counts only when no
/// CLI is installed at all. Without a key too, the first CLI: its error names a tool to install.
pub fn default_provider() -> ProviderId {
    use std::time::{Duration, Instant};
    static CHOSEN: Mutex<Option<(Instant, Vec<ProviderId>, ProviderId)>> = Mutex::new(None);
    let installed = installed_providers();
    if installed.len() < 2 {
        return choose_provider(&installed, |_| true, keyed_provider);
    }
    // Asking a CLI for its login starts it, so the answer is kept for a minute.
    let mut chosen = CHOSEN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, among, provider)) = chosen.as_ref() {
        if *among == installed && at.elapsed() < Duration::from_secs(60) {
            return *provider;
        }
    }
    let provider = choose_provider(&installed, is_logged_in, || None);
    *chosen = Some((Instant::now(), installed, provider));
    provider
}

fn choose_provider(
    installed: &[ProviderId],
    logged_in: impl Fn(ProviderId) -> bool,
    with_key: impl FnOnce() -> Option<ProviderId>,
) -> ProviderId {
    installed
        .iter()
        .copied()
        .find(|kind| logged_in(*kind))
        .or(installed.first().copied())
        .or_else(with_key)
        .unwrap_or(ProviderId::CLAUDE)
}

/// The first provider with an API key. Reading a stored key can start a program, so the answer
/// is kept for a few seconds.
fn keyed_provider() -> Option<ProviderId> {
    use std::time::Instant;
    static FOUND: Mutex<Option<(Instant, Option<ProviderId>)>> = Mutex::new(None);
    let mut found = FOUND.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, provider)) = found.as_ref() {
        if at.elapsed().as_secs() < 10 {
            return *provider;
        }
    }
    let provider = crate::providers::with_key()
        .find(|(entry, _)| entry.key().is_some())
        .map(|(entry, _)| entry.id);
    *found = Some((Instant::now(), provider));
    provider
}

#[cfg(not(test))]
fn is_logged_in(kind: ProviderId) -> bool {
    match kind {
        // `opencode` starts without a login too, with fewer models.
        ProviderId::OPENCODE => user_home_dir()
            .and_then(|home| {
                crate::sandbox::read_file(home.join(".local/share/opencode/auth.json")).ok()
            })
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .is_some_and(|auth| auth.as_object().is_some_and(|entries| !entries.is_empty())),
        // Dingo does not hand a stored OpenAI key to `codex`, so only its own login counts.
        ProviderId::CODEX => {
            user_home_dir().is_some_and(|home| home.join(".codex").join("auth.json").is_file())
        }
        kind => kind.provider().probe().available,
    }
}

#[cfg(test)]
fn is_logged_in(_: ProviderId) -> bool {
    true
}

/// The installed CLIs in order of preference. Settings are read often, so the answer is kept for
/// a few seconds. A CLI that was just installed counts after that.
#[cfg(not(test))]
fn installed_providers() -> Vec<ProviderId> {
    use std::time::Instant;
    static FOUND: Mutex<Option<(Instant, Vec<ProviderId>)>> = Mutex::new(None);
    let mut found = FOUND.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, installed)) = found.as_ref() {
        if at.elapsed().as_secs() < 10 {
            return installed.clone();
        }
    }
    let installed: Vec<ProviderId> = crate::providers::programs()
        .map(|(provider, _)| provider)
        .filter(|provider| provider.is_installed())
        .map(|provider| provider.id)
        .collect();
    *found = Some((Instant::now(), installed.clone()));
    installed
}

/// Unit tests must not depend on the computer they run on.
#[cfg(test)]
fn installed_providers() -> Vec<ProviderId> {
    vec![ProviderId::OPENCODE, ProviderId::CLAUDE]
}

/// Default CLI roles and retry limits for a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    /// `None` when nobody chose one. Read it through [`DefaultsConfig::provider`].
    pub provider: Option<ProviderId>,
    /// `None` when nobody chose one. Read it through [`DefaultsConfig::watchdog`].
    pub watchdog: Option<ProviderId>,
    pub max_retries: u32,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: u32,
    #[serde(default = "default_context_window_tokens")]
    pub context_window_tokens: u64,
    #[serde(default = "default_auto_compact_threshold_pct")]
    pub auto_compact_threshold_pct: u8,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    /// Daemon-wide cap on simultaneously active runs (`0` is treated as `1`).
    #[serde(default = "default_max_concurrent_runs")]
    pub max_concurrent_runs: usize,
    #[serde(default)]
    pub default_workflow: Option<String>,
    #[serde(default)]
    pub fallback_providers: Vec<String>,
    /// Ordered, user-configured backend:model choices, keyed by canonical role.
    pub role_fallbacks: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    #[serde(default = "default_mcp_tool_token_threshold")]
    pub mcp_tool_token_threshold: usize,
    /// Sandbox settings and `alpha_solo` widen what a run may do, so a repo can only
    /// tighten them until the user approves the file; read them through
    /// [`ProjectConfig::load_for_run`].
    #[serde(default)]
    pub sandbox: SandboxMode,
    #[serde(default)]
    pub sandbox_extra_writable: Vec<String>,
    #[serde(default)]
    pub sandbox_network: SandboxNetwork,
    /// Whether Alpha works itself too. When off it only hands out work and reads.
    #[serde(default = "default_alpha_solo")]
    pub alpha_solo: bool,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            provider: None,
            watchdog: None,
            max_retries: 2,
            max_tool_calls: default_max_tool_calls(),
            context_window_tokens: default_context_window_tokens(),
            auto_compact_threshold_pct: default_auto_compact_threshold_pct(),
            max_parallel: default_max_parallel(),
            max_concurrent_runs: default_max_concurrent_runs(),
            default_workflow: None,
            fallback_providers: Vec::new(),
            role_fallbacks: BTreeMap::new(),
            effort: None,
            mcp_tool_token_threshold: default_mcp_tool_token_threshold(),
            sandbox: SandboxMode::Off,
            sandbox_extra_writable: Vec::new(),
            sandbox_network: SandboxNetwork::default(),
            alpha_solo: default_alpha_solo(),
        }
    }
}

const fn default_alpha_solo() -> bool {
    true
}

impl DefaultsConfig {
    pub fn provider(&self) -> ProviderId {
        self.provider.unwrap_or_else(default_provider)
    }

    pub fn watchdog(&self) -> ProviderId {
        self.watchdog.unwrap_or_else(default_provider)
    }

    /// Applies these sandbox settings to commands started from the current thread, until the
    /// returned guard is dropped.
    pub(crate) fn enter_sandbox(&self, data_dir: &Path) -> crate::sandbox::SandboxGuard {
        crate::sandbox::enter_sandbox(
            self.sandbox,
            crate::sandbox::extra_writable_paths(
                &user_home_dir().unwrap_or_default(),
                data_dir,
                &self.sandbox_extra_writable,
                self.sandbox,
            ),
            self.sandbox_network,
        )
    }

    /// An explicit list (even an empty one) replaces the legacy global list.
    pub(crate) fn approved_fallbacks(&self, role: &str) -> Vec<String> {
        let canonical = crate::role_id_for_name(role);
        let Some(routes) = self.role_fallbacks.get(&canonical).or_else(|| {
            self.role_fallbacks
                .iter()
                .find(|(name, _)| crate::role_id_for_name(name) == canonical)
                .map(|(_, v)| v)
        }) else {
            return self.fallback_providers.clone();
        };
        routes
            .iter()
            .filter(|raw| {
                raw.split_once(':').is_some_and(|(kind, model)| {
                    !model.trim().is_empty() && kind.trim().parse::<ProviderId>().is_ok()
                })
            })
            .cloned()
            .collect()
    }

    /// Effective concurrent-run cap: `max_concurrent_runs` with `0` clamped to `1`.
    pub fn effective_max_concurrent_runs(&self) -> usize {
        self.max_concurrent_runs.max(1)
    }
}

/// Deterministic verification commands executed before review or merge. They run shell
/// commands, so a repo's entries run only once the user approves the file; read them through
/// [`ProjectConfig::load_for_run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VerifyConfig {
    pub commands: Vec<String>,
    /// Commands of a repo config the user has not approved. They never run, and what they
    /// guard (auto-merge, the merge queue, a goal) must not proceed as if they had passed.
    #[serde(skip)]
    pub unapproved: Vec<String>,
    /// What the user has to do about `unapproved`.
    #[serde(skip)]
    pub approval_hint: String,
}

/// Commands the user picked for this run, which need no approval.
impl From<Vec<String>> for VerifyConfig {
    fn from(commands: Vec<String>) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }
}

impl VerifyConfig {
    /// Fails when commands are waiting for approval, for callers that act on the result.
    pub fn require_approved(&self) -> Result<(), String> {
        if self.unapproved.is_empty() {
            return Ok(());
        }
        Err(format!(
            "verification did not run: {}; {}",
            crate::workspace::VERIFY_NOT_APPROVED,
            self.approval_hint
        ))
    }
}

/// What makes a new worktree ready, under `[worktree]`. The command runs like those of
/// [`VerifyConfig`]: only once the user approves the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorktreeConfig {
    /// A shell command that runs in the worktree before the agent begins, such as `npm ci`.
    pub setup: Option<String>,
    /// The command of a repo config the user has not approved. It never runs.
    #[serde(skip)]
    pub unapproved: Option<String>,
}

/// Project config file, relative to the project root. `$HOME/.dingo/config.toml` is the
/// user's own config; only its safety settings are read (see [`ProjectConfig::load_for_run`]).
pub const PROJECT_CONFIG_REL_PATH: &str = ".dingo/config.toml";

/// The safety-relevant keys a `config.toml` sets; omitted keys stay `None`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SafetyLayer {
    defaults: SafetyDefaults,
    hooks: SafetyHooks,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SafetyDefaults {
    sandbox: Option<SandboxMode>,
    sandbox_extra_writable: Option<Vec<String>>,
    sandbox_network: Option<SandboxNetwork>,
    alpha_solo: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SafetyHooks {
    post_edit: Option<Vec<String>>,
    on_finish: Option<Vec<String>>,
    diagnostics: Option<String>,
}

/// The settings that decide what runs, and how widely, outside the per-tool permission gate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Safety {
    sandbox: SandboxMode,
    sandbox_extra_writable: Vec<String>,
    sandbox_network: SandboxNetwork,
    alpha_solo: bool,
    hooks: HooksConfig,
}

impl Safety {
    fn builtin() -> Self {
        let defaults = DefaultsConfig::default();
        Self {
            sandbox: defaults.sandbox,
            sandbox_extra_writable: defaults.sandbox_extra_writable,
            sandbox_network: defaults.sandbox_network,
            alpha_solo: defaults.alpha_solo,
            hooks: HooksConfig::default(),
        }
    }

    /// Names of the settings in which `self` and `other` differ, for messages to the user.
    fn differences(&self, other: &Self) -> Vec<&'static str> {
        [
            ("sandbox", self.sandbox != other.sandbox),
            (
                "sandbox_network",
                self.sandbox_network != other.sandbox_network,
            ),
            (
                "sandbox_extra_writable",
                self.sandbox_extra_writable != other.sandbox_extra_writable,
            ),
            ("alpha_solo", self.alpha_solo != other.alpha_solo),
            ("[hooks] commands", self.hooks != other.hooks),
        ]
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect()
    }

    fn write_to(self, config: &mut ProjectConfig) {
        config.defaults.sandbox = self.sandbox;
        config.defaults.sandbox_extra_writable = self.sandbox_extra_writable;
        config.defaults.sandbox_network = self.sandbox_network;
        config.defaults.alpha_solo = self.alpha_solo;
        config.hooks = self.hooks;
    }

    /// Applies a config the user wrote or approved: each key it sets replaces the current
    /// value, and its `post_edit` / `on_finish` commands run after those already configured.
    fn apply(&mut self, layer: &SafetyLayer) {
        let d = &layer.defaults;
        self.sandbox = d.sandbox.unwrap_or(self.sandbox);
        self.sandbox_network = d.sandbox_network.unwrap_or(self.sandbox_network);
        self.alpha_solo = d.alpha_solo.unwrap_or(self.alpha_solo);
        if let Some(paths) = &d.sandbox_extra_writable {
            self.sandbox_extra_writable = paths.clone();
        }
        let h = &layer.hooks;
        self.hooks
            .post_edit
            .extend(h.post_edit.iter().flatten().cloned());
        self.hooks
            .on_finish
            .extend(h.on_finish.iter().flatten().cloned());
        if h.diagnostics.is_some() {
            self.hooks.diagnostics = h.diagnostics.clone();
        }
    }

    /// Applies a repo config the user has not approved. It can only tighten:
    /// - `sandbox`: the stricter mode wins (`off` < `workspace_write` < `read_only`).
    /// - `sandbox_network`: `deny` wins.
    /// - `sandbox_extra_writable`: may only drop the user's own entries, never add paths.
    /// - `alpha_solo`: may switch off that Alpha works itself, never on.
    /// - `[hooks]` `post_edit`, `on_finish`, `diagnostics`: ignored, since they run commands.
    fn tighten(&mut self, layer: &SafetyLayer) {
        fn rank(mode: SandboxMode) -> u8 {
            match mode {
                SandboxMode::Off => 0,
                SandboxMode::WorkspaceWrite => 1,
                SandboxMode::ReadOnly => 2,
            }
        }
        let d = &layer.defaults;
        if let Some(mode) = d.sandbox.filter(|mode| rank(*mode) > rank(self.sandbox)) {
            self.sandbox = mode;
        }
        if d.sandbox_network == Some(SandboxNetwork::Deny) {
            self.sandbox_network = SandboxNetwork::Deny;
        }
        if let Some(paths) = &d.sandbox_extra_writable {
            self.sandbox_extra_writable
                .retain(|path| paths.contains(path));
        }
        self.alpha_solo &= d.alpha_solo.unwrap_or(true);
    }
}

/// Whether `a` and `b` name the same existing file.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Reads a settings file, treating a missing one as `None`. When the file or its folder is a
/// link that points nowhere, that is an error, since the user meant to have settings there.
pub(crate) fn read_user_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let points_nowhere = |path: &Path| path.is_symlink() && !path.exists();
    match crate::sandbox::read_file(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let link = [Some(path), path.parent()]
                .into_iter()
                .flatten()
                .find(|path| points_nowhere(path));
            match link {
                Some(link) => Err(format!("{} is a link that points nowhere", link.display())),
                None => Ok(None),
            }
        }
        Err(err) => Err(err.to_string()),
    }
}

fn parse_safety_layer(raw: &[u8]) -> Result<SafetyLayer, String> {
    let text = std::str::from_utf8(raw).map_err(|err| err.to_string())?;
    toml::from_str(text).map_err(|err| crate::parse_error::toml(text, &err))
}

/// Checks that the user's own settings under `<home>/.dingo` can be used: `config.toml`,
/// `permissions.toml`, and `hooks.toml`. Each holds safety rules, so a run must not start
/// without them when one exists but cannot be read or parsed.
pub fn check_user_settings(home_dir: Option<&Path>) -> Result<(), ConfigError> {
    type Check = fn(&[u8]) -> Result<(), String>;
    let files: [(&str, Check); 3] = [
        (PROJECT_CONFIG_REL_PATH, |raw| {
            parse_safety_layer(raw).map(drop)
        }),
        (
            crate::permissions::PROJECT_PERMISSIONS_REL_PATH,
            crate::permissions::check_user_permissions,
        ),
        (
            crate::hooks::PROJECT_HOOKS_REL_PATH,
            crate::hooks::check_user_hooks,
        ),
    ];
    let Some(home) = home_dir else {
        return Ok(());
    };
    for (rel, check) in files {
        let path = home.join(rel);
        read_user_file(&path)
            .and_then(|raw| raw.map_or(Ok(()), |raw| check(&raw)))
            .map_err(|reason| ConfigError::UserSettings { path, reason })?;
    }
    Ok(())
}

impl ProjectConfig {
    /// Loads the config a run in `project_root` uses, with its safety settings (sandbox,
    /// `alpha_solo`, `[hooks]`) resolved in layers: built-in defaults, then the user's
    /// `$HOME/.dingo/config.toml`, then the repo's `.dingo/config.toml`. The repo layer may
    /// only tighten them (see `Safety::tighten`), and its `[verify]` commands and `[worktree]`
    /// setup are held back in [`VerifyConfig::unapproved`] and [`WorktreeConfig::unapproved`],
    /// until the user approves its exact bytes with `dingo trust approve config`. A missing, unreadable, or malformed repo config yields
    /// the defaults plus the user's safety settings, so a broken repo file never drops them.
    /// A broken user file yields the strictest settings; to start a run, call
    /// [`ProjectConfig::load_for_new_run`], which reports it.
    pub fn load_for_run(project_root: &Path, data_dir: &Path) -> Self {
        Self::load_for_run_with(project_root, user_home_dir().as_deref(), data_dir)
    }

    /// [`ProjectConfig::load_for_run`] for callers that start work: a repo config or one of the
    /// user's own settings files (see [`check_user_settings`]) that exists but cannot be used
    /// is an error.
    pub fn load_for_new_run(project_root: &Path, data_dir: &Path) -> Result<Self, ConfigError> {
        check_user_settings(user_home_dir().as_deref())?;
        Self::load_from_dir(project_root)?;
        Ok(Self::load_for_run(project_root, data_dir))
    }

    /// [`ProjectConfig::load_for_run`] with an explicit home.
    pub fn load_for_run_with(
        project_root: &Path,
        home_dir: Option<&Path>,
        data_dir: &Path,
    ) -> Self {
        Self::resolve_for_run(project_root, home_dir, data_dir).0
    }

    /// [`ProjectConfig::load_for_run_with`], plus the names of the repo settings it left out
    /// because the user has not approved them.
    pub(crate) fn resolve_for_run(
        project_root: &Path,
        home_dir: Option<&Path>,
        data_dir: &Path,
    ) -> (Self, Vec<&'static str>) {
        let repo_path = project_root.join(PROJECT_CONFIG_REL_PATH);
        let repo = crate::sandbox::read_text(&repo_path).ok().and_then(|raw| {
            let config = Self::from_toml_str(&raw).ok()?;
            let layer = toml::from_str::<SafetyLayer>(&raw).ok()?;
            Some((config, layer, raw))
        });

        let user_path = home_dir.map(|home| home.join(PROJECT_CONFIG_REL_PATH));
        let repo_is_user_file = user_path
            .as_deref()
            .is_some_and(|path| same_file(path, &repo_path));
        let mut safety = Safety::builtin();
        let mut user_file_works = true;
        if let Some(path) = user_path {
            let layer =
                read_user_file(&path).and_then(|raw| parse_safety_layer(&raw.unwrap_or_default()));
            match layer {
                Ok(layer) => safety.apply(&layer),
                Err(_) => {
                    user_file_works = false;
                    safety.sandbox = SandboxMode::ReadOnly;
                    safety.sandbox_network = SandboxNetwork::Deny;
                }
            }
        }

        let mut held_back = Vec::new();
        let Some((mut config, layer, raw)) = repo else {
            let mut config = Self::default();
            safety.write_to(&mut config);
            return (config, held_back);
        };
        if repo_is_user_file {
            // The user layer above already applied it.
        } else if crate::trust::is_project_file_trusted(
            data_dir,
            crate::trust::TrustKind::Config,
            project_root,
            raw.as_bytes(),
        ) {
            // The user approved it on top of their own rules, not instead of them.
            if user_file_works {
                safety.apply(&layer);
            } else {
                safety.tighten(&layer);
            }
        } else {
            let mut approved = safety.clone();
            approved.apply(&layer);
            safety.tighten(&layer);
            held_back = approved.differences(&safety);
            config.verify.unapproved = std::mem::take(&mut config.verify.commands);
            if !config.verify.unapproved.is_empty() {
                held_back.push("[verify] commands");
            }
            config.worktree.unapproved = config.worktree.setup.take();
            if config.worktree.unapproved.is_some() {
                held_back.push("[worktree] setup");
            }
            config.verify.approval_hint = crate::trust::approval_hint(
                data_dir,
                crate::trust::TrustKind::Config,
                None,
                project_root,
            );
        }
        safety.write_to(&mut config);
        (config, held_back)
    }

    /// Parses a `.dingo/config.toml` string into [`ProjectConfig`].
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        toml::from_str(&crate::store::old_names::settings(input))
            .map_err(|err| ConfigError::TomlParse(crate::parse_error::toml(input, &err)))
    }

    /// Loads `<project_dir>/.dingo/config.toml` if it exists, as written: its safety
    /// settings and `[verify]` commands are not checked against the user's approval, so a run
    /// reads them through [`ProjectConfig::load_for_run`].
    pub fn load_from_dir(project_dir: &Path) -> Result<Option<Self>, ConfigError> {
        let config_path = project_dir.join(".dingo").join("config.toml");
        if !config_path.exists() {
            return Ok(None);
        }
        let raw = crate::sandbox::read_text(config_path)?;
        Ok(Some(Self::from_toml_str(&raw)?))
    }

    /// The `.dingo/config.toml` that `dingo init` writes. It names a check only when it fits the
    /// project: a check that cannot pass there fails every run.
    pub fn default_toml(project_dir: &Path) -> String {
        let commands = if project_dir.join("Cargo.toml").is_file() {
            "commands = [\n  \"cargo test --workspace\",\n]\n"
        } else {
            "# Commands that must pass before a change counts as done, for example:\n\
             # commands = [\"npm test\"]\n"
        };
        let settings = r#"# Dingo project configuration

[defaults]
# Dingo uses the first of claude, codex, opencode and agy that has a login.
# Uncomment these to choose one for everyone who works on this project.
# agent = "claude"
# Watchdog = "claude"
max_retries = 2

[verify]
"#;
        format!("{settings}{commands}")
    }
}

/// Initializes `.dingo/config.toml` and default role templates under `project_dir`.
pub fn init_project(project_dir: &Path, force: bool) -> Result<PathBuf, ConfigError> {
    let dingo_dir = project_dir.join(".dingo");
    let roles_dir = dingo_dir.join("roles");
    let config_path = dingo_dir.join("config.toml");

    if config_path.exists() && !force {
        return Err(ConfigError::AlreadyInitialized(config_path));
    }

    fs::create_dir_all(&roles_dir)?;
    crate::sandbox::write_file(&config_path, ProjectConfig::default_toml(project_dir))?;
    crate::sandbox::write_file(roles_dir.join("hunter.md"), DEFAULT_HUNTER_ROLE)?;
    crate::sandbox::write_file(roles_dir.join("watchdog.md"), DEFAULT_WATCHDOG_ROLE)?;

    Ok(config_path)
}

/// Validates that `role_name` is a safe single-segment identifier (`[A-Za-z0-9_-]+`).
pub fn validate_role_name(role_name: &str) -> Result<String, ConfigError> {
    let trimmed = role_name.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(ConfigError::InvalidRoleName(role_name.to_owned()));
    }
    Ok(trimmed.to_owned())
}

pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        home_dir_from_parts(
            env::var("USERPROFILE").ok().as_deref(),
            env::var("HOME").ok().as_deref(),
            env::var("HOMEDRIVE").ok().as_deref(),
            env::var("HOMEPATH").ok().as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        home_dir_from_parts(None, env::var("HOME").ok().as_deref(), None, None)
    }
}

/// Resolves a home directory from explicit environment values. Windows prefers
/// `USERPROFILE`, then `HOME`, then `HOMEDRIVE` + `HOMEPATH`; Unix only passes `HOME`.
fn home_dir_from_parts(
    userprofile: Option<&str>,
    home: Option<&str>,
    homedrive: Option<&str>,
    homepath: Option<&str>,
) -> Option<PathBuf> {
    let clean = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    if let Some(path) = clean(userprofile) {
        return Some(path);
    }
    if let Some(path) = clean(home) {
        return Some(path);
    }
    match (clean(homedrive), clean(homepath)) {
        (Some(drive), Some(path)) => {
            let mut combined = drive.into_os_string();
            combined.push(path);
            Some(PathBuf::from(combined))
        }
        _ => None,
    }
}

/// A role file as a run opens it: whose it is and what it sets.
struct RoleFile {
    from_repo: bool,
    instructions: String,
    permission: Option<RolePermissionProfile>,
}

/// Opens the file the instructions of `role_name` come from: the first of the repo's and the
/// user's `.dingo/roles/<role_name>.md` that has any. The file system decides which file that
/// name opens, so callers must judge the returned file and never look the name up again.
fn open_role_file(
    project_dir: &Path,
    user_home: Option<&Path>,
    role_name: &str,
) -> Option<RoleFile> {
    let file_name = format!("{}.md", validate_role_name(role_name).ok()?);
    let repo_dir = project_dir.join(".dingo").join("roles");
    let user_dir = user_home.map(|home| home.join(".dingo").join("roles"));
    let repo_is_user_dir = user_dir
        .as_deref()
        .is_some_and(|dir| same_file(dir, &repo_dir));

    let candidates = [(!repo_is_user_dir, Some(repo_dir)), (false, user_dir)];
    candidates.into_iter().find_map(|(from_repo, dir)| {
        let raw = crate::sandbox::read_text(dir?.join(&file_name)).ok()?;
        let fm = parse_role_frontmatter(&raw);
        let body = strip_markdown_frontmatter(&raw).trim();
        let mut instructions = if !body.is_empty() {
            body.to_owned()
        } else {
            fm.instructions.unwrap_or_default().trim().to_owned()
        };
        if instructions.is_empty() {
            return None;
        }
        if !fm.skills.is_empty() {
            instructions.push_str(
                "\n\nPrioritized installed skills for this role (load with `load_skill` when relevant; do not install new packages): ",
            );
            instructions.push_str(&fm.skills.join(", "));
        }
        Some(RoleFile {
            from_repo,
            instructions,
            permission: fm.permission,
        })
    })
}

/// [`open_role_file`] for the role a run works in. A custom role without instructions of its
/// own works from the hunter's; the other built-in roles have their own behaviour instead.
fn open_run_role_file(
    project_dir: &Path,
    user_home: Option<&Path>,
    role_name: &str,
) -> Option<RoleFile> {
    open_role_file(project_dir, user_home, role_name).or_else(|| {
        match crate::role_id_for_name(role_name).as_str() {
            "alpha" | "scout" | "adviser" | "watchdog" => None,
            _ => open_role_file(project_dir, user_home, "hunter"),
        }
    })
}

/// Loads `.dingo/roles/<role_name>.md` (falling back to `$HOME/.dingo/roles/<role_name>.md`)
/// and strips any leading YAML frontmatter. The role a run works in needs
/// [`load_run_role_instructions`], which matches its permission mode.
pub fn load_role_instructions(project_dir: &Path, role_name: &str) -> Option<String> {
    let home = user_home_dir();
    load_role_instructions_with(project_dir, home.as_deref(), role_name)
}

/// Same as [`load_role_instructions`] with an explicit home directory for deterministic testing.
pub fn load_role_instructions_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    role_name: &str,
) -> Option<String> {
    open_role_file(project_dir, user_home, role_name).map(|file| file.instructions)
}

/// The instructions a run of `role_name` works from: the role's own, else the hunter's for a
/// custom role. [`role_permission_mode`] judges the same file.
pub fn load_run_role_instructions(project_dir: &Path, role_name: &str) -> Option<String> {
    load_run_role_instructions_with(project_dir, user_home_dir().as_deref(), role_name)
}

/// Same as [`load_run_role_instructions`] with an explicit home directory.
pub fn load_run_role_instructions_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    role_name: &str,
) -> Option<String> {
    open_run_role_file(project_dir, user_home, role_name).map(|file| file.instructions)
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return trimmed[1..trimmed.len() - 1].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn parse_yaml_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let mut out = Vec::new();
    for item in inner.split(',') {
        let name = unquote_yaml_scalar(item);
        if !name.is_empty() && !out.iter().any(|existing| existing == &name) {
            out.push(name);
        }
    }
    out
}

/// Parses role markdown frontmatter, including `instructions`, `skills`, default soul,
/// and permission profile (`read-only` or `write`). Missing or malformed frontmatter
/// yields an empty [`RoleFrontmatter`].
pub fn parse_role_frontmatter(raw: &str) -> RoleFrontmatter {
    let normalized = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return RoleFrontmatter::default();
    };
    let Some(end_idx) = rest.find("\n---") else {
        return RoleFrontmatter::default();
    };
    let header = &rest[..end_idx];
    let lines: Vec<&str> = header.lines().collect();
    let mut out = RoleFrontmatter::default();
    let mut index = 0usize;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            index += 1;
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase().replace('-', "_");
        let raw_val = raw_val.trim();

        if matches!(key.as_str(), "instructions" | "instruction")
            && matches!(raw_val, "|" | "|-" | ">" | ">-")
        {
            let folded = raw_val.starts_with('>');
            let mut parts = Vec::new();
            let mut next = index + 1;
            while next < lines.len() {
                let candidate = lines[next];
                if candidate.trim().is_empty() {
                    parts.push(String::new());
                    next += 1;
                    continue;
                }
                if !candidate.starts_with(' ') && !candidate.starts_with('\t') {
                    break;
                }
                parts.push(candidate.trim().to_owned());
                next += 1;
            }
            let joined = if folded {
                parts
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                parts.join("\n").trim_end().to_owned()
            };
            if !joined.trim().is_empty() {
                out.instructions = Some(joined);
            }
            index = next;
            continue;
        }

        if matches!(key.as_str(), "skills" | "skill") && raw_val.is_empty() {
            let mut list = Vec::new();
            let mut next = index + 1;
            while next < lines.len() {
                let candidate = lines[next].trim();
                if let Some(item) = candidate.strip_prefix('-') {
                    let item = unquote_yaml_scalar(item);
                    if !item.is_empty() && !list.iter().any(|existing| existing == &item) {
                        list.push(item);
                    }
                    next += 1;
                } else {
                    break;
                }
            }
            out.skills = list;
            index = next;
            continue;
        }

        let val = unquote_yaml_scalar(raw_val);
        if val.is_empty() {
            index += 1;
            continue;
        }
        match crate::store::old_names::field(&key) {
            "name" => out.name = Some(val),
            "description" => out.description = Some(val),
            "provider" => {
                if let Ok(parsed) = val.parse::<ProviderId>() {
                    out.provider = Some(parsed);
                }
            }
            "model" => out.model = Some(val),
            "instructions" | "instruction" => out.instructions = Some(val),
            "skills" | "skill" => out.skills = parse_yaml_list(raw_val),
            "soul" | "default_soul" | "default_soul_name" => out.default_soul = Some(val),
            "permission" | "permission_profile" | "permissions" | "profile" => {
                if let Ok(profile) = val.parse::<RolePermissionProfile>() {
                    out.permission = Some(profile);
                }
            }
            _ => {}
        }
        index += 1;
    }
    out
}

/// The role files directly under `dir`, in no particular order.
fn read_roles_in_dir(dir: &Path) -> Vec<RoleSummary> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut roles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") || !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(raw) = crate::sandbox::read_text(&path) else {
            continue;
        };
        let fm = parse_role_frontmatter(&raw);
        let name = fm.name.unwrap_or_else(|| stem.to_owned());
        let description = fm.description.unwrap_or_else(|| {
            strip_markdown_frontmatter(&raw)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("Custom agent role")
                .to_owned()
        });
        roles.push(RoleSummary {
            name,
            description,
            path,
            provider: fm.provider,
            model: fm.model,
            skills: fm.skills,
            default_soul: fm.default_soul,
            permission: fm.permission,
        });
    }
    roles
}

fn collect_roles_from_dir(dir: &Path, out: &mut BTreeMap<String, RoleSummary>) {
    for role in read_roles_in_dir(dir) {
        out.insert(role.name.clone(), role);
    }
}

/// Discovers role definitions from `$HOME/.dingo/roles/*.md` and `<project_root>/.dingo/roles/*.md`.
pub fn discover_roles(project_root: &Path) -> Vec<RoleSummary> {
    let home = user_home_dir();
    discover_roles_with(project_root, home.as_deref())
}

/// Same as [`discover_roles`] with an explicit user home directory for deterministic testing.
pub fn discover_roles_with(project_root: &Path, user_home: Option<&Path>) -> Vec<RoleSummary> {
    let mut map = BTreeMap::new();
    if let Some(home) = user_home {
        collect_roles_from_dir(&home.join(".dingo").join("roles"), &mut map);
    }
    collect_roles_from_dir(&project_root.join(".dingo").join("roles"), &mut map);
    map.into_values().collect()
}

/// Loads metadata for a single role by name (project overrides global).
/// The name may be written in any case.
pub fn load_role_summary(project_root: &Path, role_name: &str) -> Option<RoleSummary> {
    find_role(discover_roles(project_root), role_name)
}

fn find_role(roles: Vec<RoleSummary>, role_name: &str) -> Option<RoleSummary> {
    let canonical = crate::role_id_for_name(role_name);
    roles
        .iter()
        .find(|r| r.name == canonical || r.name == role_name)
        .cloned()
        .or_else(|| {
            roles
                .into_iter()
                .find(|r| crate::role_id_for_name(&r.name) == canonical)
        })
}

/// The permission mode a run of `role_name` starts in, given the mode of the user's
/// resolved policy; see [`role_permission_mode_with`].
pub fn role_permission_mode(
    project_root: &Path,
    role_name: &str,
    policy_mode: PermissionMode,
) -> PermissionMode {
    role_permission_mode_with(
        project_root,
        user_home_dir().as_deref(),
        role_name,
        policy_mode,
    )
    .0
}

/// The loosest mode a run of `role_name` may have, whatever mode the user picks for the
/// session: read-only when its role file says so, `auto` otherwise.
pub fn role_mode_limit(project_root: &Path, role_name: &str) -> PermissionMode {
    role_permission_mode(project_root, role_name, PermissionMode::Auto)
}

/// Applies the role's `permission:` profile to `policy_mode`. A role in the user's own
/// `<home>/.dingo/roles` sets the mode. A repo role can only tighten it, and while the run
/// takes anything from a repo file, the user's `write` grant does not apply: the user granted
/// it to their own instructions, not to the repo's. Also returns whether a repo file asked for
/// more than it got.
pub(crate) fn role_permission_mode_with(
    project_root: &Path,
    user_home: Option<&Path>,
    role_name: &str,
    policy_mode: PermissionMode,
) -> (PermissionMode, bool) {
    let mode_of = RolePermissionProfile::permission_mode;
    let repo_dir = project_root.join(".dingo").join("roles");
    let user_dir = user_home.map(|home| home.join(".dingo").join("roles"));
    let repo_is_user_dir = user_dir
        .as_deref()
        .is_some_and(|dir| same_file(dir, &repo_dir));

    // The run takes its instructions from one file and its metadata from the role that
    // declares the name; either one can come from the repo.
    let opened = open_run_role_file(project_root, user_home, role_name);
    let declared = find_role(discover_roles_with(project_root, user_home), role_name);
    let user_declared = user_dir
        .as_deref()
        .and_then(|dir| find_role(read_roles_in_dir(dir), role_name));
    let (repo_opened, user_opened) = opened.iter().partition::<Vec<_>, _>(|file| file.from_repo);

    let user_mode = user_opened
        .iter()
        .map(|file| file.permission)
        .chain(user_declared.map(|role| role.permission))
        .flatten()
        .map(mode_of)
        .reduce(PermissionMode::stricter);
    let repo_files: Vec<Option<PermissionMode>> = repo_opened
        .iter()
        .map(|file| file.permission.map(mode_of))
        .chain(
            declared
                .iter()
                .filter(|role| !repo_is_user_dir && role.path.starts_with(&repo_dir))
                .map(|role| role.permission.map(mode_of)),
        )
        .collect();
    if repo_files.is_empty() {
        return (user_mode.unwrap_or(policy_mode), false);
    }

    let mode = repo_files
        .iter()
        .filter_map(|asked| *asked)
        .chain(user_mode)
        .fold(policy_mode, PermissionMode::stricter);
    let refused = repo_files
        .iter()
        .filter_map(|asked| *asked)
        .any(|asked| asked.stricter(mode) != asked);
    (mode, refused)
}

/// Formats discovered roles into a concise bulleted catalog for system instructions.
pub fn format_roles_catalog(roles: &[RoleSummary], limit: usize) -> String {
    let mut lines = Vec::new();
    for role in roles.iter().take(limit) {
        let mut suffix = Vec::new();
        if let Some(provider) = role.provider {
            suffix.push(format!("backend={provider}"));
        }
        if let Some(model) = &role.model {
            suffix.push(format!("model={model}"));
        }
        let display = crate::role_display_name(&role.name);
        if suffix.is_empty() {
            lines.push(format!("- `{display}`: {}", role.description));
        } else {
            lines.push(format!(
                "- `{}` ({}): {}",
                display,
                suffix.join(", "),
                role.description
            ));
        }
    }
    lines.join("\n")
}

/// Creates or overwrites a role markdown definition in `<project_dir>/.dingo/roles/<name>.md`
/// or `$HOME/.dingo/roles/<name>.md` when `global == true`.
pub fn create_role(
    project_dir: &Path,
    global: bool,
    name: &str,
    description: &str,
    instructions: &str,
    provider: Option<ProviderId>,
    model: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    let home = user_home_dir();
    create_role_with(
        project_dir,
        home.as_deref(),
        global,
        name,
        description,
        instructions,
        provider,
        model,
    )
}

/// Same as [`create_role`] with an explicit home directory for deterministic testing.
#[allow(clippy::too_many_arguments)]
pub fn create_role_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    name: &str,
    description: &str,
    instructions: &str,
    provider: Option<ProviderId>,
    model: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    let valid_name = validate_role_name(name)?;
    let roles_dir = if global {
        user_home
            .ok_or(ConfigError::MissingHomeDir)?
            .join(".dingo")
            .join("roles")
    } else {
        project_dir.join(".dingo").join("roles")
    };
    fs::create_dir_all(&roles_dir)?;

    let clean_desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut doc = format!("---\nname: {valid_name}\ndescription: {clean_desc}\n");
    if let Some(w) = provider {
        doc.push_str(&format!("provider: {w}\n"));
    }
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        doc.push_str(&format!("model: {m}\n"));
    }
    doc.push_str("---\n\n");
    doc.push_str(instructions.trim());
    doc.push('\n');

    let path = roles_dir.join(format!("{valid_name}.md"));
    crate::sandbox::write_file(&path, doc)?;
    Ok(path)
}

/// Returns `true` when `role_name` is built-in or has a project/global role markdown file.
pub fn is_known_role(project_root: &Path, role_name: &str) -> bool {
    let Ok(valid) = validate_role_name(role_name) else {
        return false;
    };
    let canonical = crate::role_id_for_name(&valid);
    BUILTIN_ROLE_NAMES.contains(&canonical.as_str())
        || load_role_summary(project_root, &canonical).is_some()
}

/// Validates that `role_name` is safe and known (built-in or discovered custom role).
pub fn validate_known_role(project_root: &Path, role_name: &str) -> Result<String, ConfigError> {
    let valid = validate_role_name(role_name)?;
    let canonical = crate::role_id_for_name(&valid);
    if BUILTIN_ROLE_NAMES.contains(&canonical.as_str())
        || load_role_summary(project_root, &canonical).is_some()
    {
        Ok(canonical)
    } else {
        Err(ConfigError::RoleNotFound(valid))
    }
}

/// Renders a canonical role markdown document from [`RoleDefinition`].
pub fn render_role_markdown(def: &RoleDefinition) -> String {
    let clean_desc = def
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut doc = format!("---\nname: {}\ndescription: {clean_desc}\n", def.name);
    if let Some(provider) = def.provider {
        doc.push_str(&format!("provider: {provider}\n"));
    }
    if let Some(model) = def
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        doc.push_str(&format!("model: {model}\n"));
    }
    if !def.skills.is_empty() {
        doc.push_str(&format!("skills: [{}]\n", def.skills.join(", ")));
    }
    if let Some(soul) = def
        .default_soul
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        doc.push_str(&format!("default_soul: {soul}\n"));
    }
    if let Some(permission) = def.permission {
        doc.push_str(&format!("permission: {permission}\n"));
    }
    doc.push_str("---\n\n");
    doc.push_str(def.instructions.trim());
    doc.push('\n');
    doc
}

/// Resolves the markdown path for a role write/delete, optionally requiring existence.
fn role_file_path(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    name: &str,
    must_exist: bool,
) -> Result<PathBuf, ConfigError> {
    let valid = validate_role_name(name)?;
    let project_path = project_dir
        .join(".dingo")
        .join("roles")
        .join(format!("{valid}.md"));
    let global_path = user_home.map(|home| {
        home.join(".dingo")
            .join("roles")
            .join(format!("{valid}.md"))
    });

    if global {
        let Some(path) = global_path else {
            return Err(ConfigError::MissingHomeDir);
        };
        if must_exist && !path.exists() {
            return Err(ConfigError::RoleNotFound(valid));
        }
        return Ok(path);
    }
    if project_path.exists() || !must_exist {
        return Ok(project_path);
    }
    if let Some(path) = global_path {
        if path.exists() {
            return Ok(path);
        }
    }
    Err(ConfigError::RoleNotFound(valid))
}

/// Writes a full role definition (including skills, default soul, permission profile) to
/// `<project_dir>/.dingo/roles/<name>.md` or `$HOME/.dingo/roles/<name>.md`.
pub fn write_role_definition(
    project_dir: &Path,
    global: bool,
    def: &RoleDefinition,
) -> Result<PathBuf, ConfigError> {
    let home = user_home_dir();
    write_role_definition_with(project_dir, home.as_deref(), global, def)
}

/// Same as [`write_role_definition`] with an explicit home directory for deterministic testing.
pub fn write_role_definition_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    def: &RoleDefinition,
) -> Result<PathBuf, ConfigError> {
    let valid_name = validate_role_name(&def.name)?;
    let mut normalized = def.clone();
    normalized.name = valid_name.clone();
    normalized.description = def
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.description.is_empty() {
        normalized.description = format!("Custom {valid_name} role");
    }
    normalized.skills = def
        .skills
        .iter()
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_owned())
        .filter(|s| !s.is_empty())
        .fold(Vec::new(), |mut acc, skill| {
            if !acc.iter().any(|existing| existing == &skill) {
                acc.push(skill);
            }
            acc
        });
    normalized.default_soul = def
        .default_soul
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    normalized.model = def
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let path = role_file_path(project_dir, user_home, global, &valid_name, false)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::sandbox::write_file(&path, render_role_markdown(&normalized))?;
    Ok(path)
}

/// Deletes a role markdown definition using the process user home directory.
pub fn delete_role(project_dir: &Path, global: bool, name: &str) -> Result<PathBuf, ConfigError> {
    let home = user_home_dir();
    delete_role_with(project_dir, home.as_deref(), global, name)
}

/// Resolves the existing role markdown path for editing (project copy first, then global).
pub fn locate_role_path(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    name: &str,
) -> Result<PathBuf, ConfigError> {
    role_file_path(project_dir, user_home, global, name, true)
}

/// Deletes a role markdown definition from project or global scope.
pub fn delete_role_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    name: &str,
) -> Result<PathBuf, ConfigError> {
    let valid = validate_role_name(name)?;
    let path = if global {
        user_home
            .ok_or(ConfigError::MissingHomeDir)?
            .join(".dingo")
            .join("roles")
            .join(format!("{valid}.md"))
    } else {
        project_dir
            .join(".dingo")
            .join("roles")
            .join(format!("{valid}.md"))
    };
    if !path.exists() {
        return Err(ConfigError::RoleNotFound(valid));
    }
    fs::remove_file(&path)?;
    Ok(path)
}

/// Loads static project instruction files (`AGENTS.md`, `CLAUDE.md`, `.dingo/CONTEXT.md`)
/// in deterministic order for prompt-cache-friendly injection. For a project in a subfolder of
/// its repository, `AGENTS.md` and `CLAUDE.md` of the folders above follow, since the vendor
/// CLIs do not read those while the repository's settings are off.
pub fn load_project_context(project_root: &Path) -> Option<String> {
    let mut files: Vec<String> = PROJECT_CONTEXT_FILES.map(str::to_owned).to_vec();
    let above = crate::cli_settings::checkout_of(project_root)
        .and_then(|checkout| project_root.strip_prefix(checkout).ok())
        .map_or(0, |below| below.components().count());
    for level in 1..=above {
        files.extend(["AGENTS.md", "CLAUDE.md"].map(|name| "../".repeat(level) + name));
    }
    join_instruction_files(project_root, &files)
}

/// Like [`load_project_context`], with nothing from the folders around.
pub(crate) fn load_context_inside(folder: &Path) -> Option<String> {
    join_instruction_files(folder, &PROJECT_CONTEXT_FILES.map(str::to_owned))
}

/// The text of those `files` that exist, by path relative to `dir`, each under its name and
/// clipped to [`MAX_PROJECT_CONTEXT_BYTES`] together.
pub(crate) fn join_instruction_files(dir: &Path, files: &[String]) -> Option<String> {
    let mut sections = Vec::new();
    for rel in files {
        let Ok(raw) = crate::sandbox::read_text(dir.join(rel)) else {
            continue;
        };
        let (sanitized, _) = crate::security::strip_invisible_unicode(&raw);
        let trimmed = sanitized.trim();
        if trimmed.is_empty() {
            continue;
        }
        sections.push(format!("## {rel}\n{trimmed}"));
    }

    if sections.is_empty() {
        return None;
    }

    let joined = sections.join("\n\n");
    if joined.len() <= MAX_PROJECT_CONTEXT_BYTES {
        return Some(joined);
    }

    let mut end = MAX_PROJECT_CONTEXT_BYTES;
    while !joined.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!(
        "{}\n… [project context truncated] Read the rest in the files.",
        &joined[..end]
    ))
}

/// Strips leading `--- ... ---` YAML frontmatter from a markdown document.
pub fn strip_markdown_frontmatter(input: &str) -> &str {
    let normalized = input.strip_prefix('\u{feff}').unwrap_or(input);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return input;
    };

    if let Some(idx) = rest.find("\n---") {
        let after_marker = &rest[idx + 4..];
        if let Some(stripped) = after_marker
            .strip_prefix('\n')
            .or_else(|| after_marker.strip_prefix("\r\n"))
        {
            return stripped;
        }
        if after_marker.is_empty() {
            return "";
        }
    }

    input
}

/// Resolves the local runtime data directory (`state.db`, worktrees) using explicit inputs.
pub fn resolve_data_dir_with(
    dingo_home: Option<&str>,
    home_dir: Option<&str>,
) -> Result<PathBuf, ConfigError> {
    resolve_data_dir_inner(
        dingo_home,
        home_dir,
        env::var("LOCALAPPDATA").ok().as_deref(),
        cfg!(windows),
    )
}

fn resolve_data_dir_inner(
    dingo_home: Option<&str>,
    home_dir: Option<&str>,
    local_appdata: Option<&str>,
    windows: bool,
) -> Result<PathBuf, ConfigError> {
    if let Some(custom) = dingo_home.map(str::trim).filter(|val| !val.is_empty()) {
        return Ok(PathBuf::from(custom));
    }

    let home = home_dir
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .ok_or(ConfigError::MissingHomeDir)?;
    let home = Path::new(home);

    if windows {
        if let Some(local) = local_appdata.map(str::trim).filter(|val| !val.is_empty()) {
            return Ok(Path::new(local).join("dingo"));
        }
        return Ok(home.join("AppData").join("Local").join("dingo"));
    }

    Ok(home.join(".local").join("share").join("dingo"))
}

/// Resolves the local runtime data directory from `DINGO_HOME` or the platform home:
/// `$HOME/.local/share/dingo` on Unix, `%LOCALAPPDATA%\dingo` (or `%USERPROFILE%\AppData\Local\dingo`)
/// on Windows.
pub fn resolve_data_dir() -> Result<PathBuf, ConfigError> {
    let dingo_home = env::var("DINGO_HOME").ok();
    let home = user_home_dir();
    let home_str = home.as_ref().and_then(|path| path.to_str());
    resolve_data_dir_with(dingo_home.as_deref(), home_str)
}

/// Validates a Dingo profile name (`-p <name>` / `DINGO_PROFILE`).
/// Only ASCII alphanumerics, `-`, and `_` are allowed (1..=64 chars) to prevent path traversal.
pub fn validate_profile_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("profile name must not be empty".to_owned());
    }
    if trimmed.len() > 64 {
        return Err("profile name must be at most 64 characters".to_owned());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(format!(
            "invalid profile name '{trimmed}': only ASCII letters, digits, '-' and '_' are allowed"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Resolves an isolated profile data directory under `<base_data_dir>/profiles/<name>`
/// when `profile` is provided, or returns `base_data_dir` unchanged otherwise.
pub fn resolve_profile_data_dir(
    base_data_dir: &Path,
    profile: Option<&str>,
) -> Result<PathBuf, String> {
    match profile.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(base_data_dir.to_path_buf()),
        Some(name) => {
            let valid = validate_profile_name(name)?;
            Ok(base_data_dir.join("profiles").join(valid))
        }
    }
}

/// The profile whose data directory `data_dir` is, or `None` for the default one.
pub fn profile_of_data_dir(data_dir: &Path) -> Option<String> {
    let profiles = resolve_data_dir().ok()?.join("profiles");
    let name = data_dir.strip_prefix(profiles).ok()?.to_str()?;
    validate_profile_name(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_concurrent_runs_default_zero_and_parse() {
        assert_eq!(DefaultsConfig::default().max_concurrent_runs, 8);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_retries = 1\n").unwrap();
        assert_eq!(cfg.defaults.max_concurrent_runs, 8);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_concurrent_runs = 3\n").unwrap();
        assert_eq!(cfg.defaults.effective_max_concurrent_runs(), 3);
        let cfg = ProjectConfig::from_toml_str("[defaults]\nmax_concurrent_runs = 0\n").unwrap();
        assert_eq!(cfg.defaults.max_concurrent_runs, 0);
        assert_eq!(cfg.defaults.effective_max_concurrent_runs(), 1);
    }

    #[test]
    fn skills_idle_learning_defaults_and_toml_parse() {
        let defaults = SkillsConfig::default();
        assert!(defaults.idle_learn);
        assert_eq!(defaults.idle_after_hours, 6);
        assert_eq!(defaults.idle_explore_limit, 10);

        let empty = ProjectConfig::from_toml_str("").unwrap();
        assert!(empty.skills.idle_learn);
        assert_eq!(empty.skills.idle_after_hours, 6);
        assert_eq!(empty.skills.idle_explore_limit, 10);

        let legacy =
            ProjectConfig::from_toml_str("[skills]\npinned = [\"a\"]\ndisabled = [\"b\"]\n")
                .unwrap();
        assert_eq!(legacy.skills.pinned, vec!["a"]);
        assert_eq!(legacy.skills.disabled, vec!["b"]);
        assert!(legacy.skills.idle_learn);
        assert_eq!(legacy.skills.idle_after_hours, 6);
        assert_eq!(legacy.skills.idle_explore_limit, 10);

        let custom = ProjectConfig::from_toml_str(
            "[skills]\nidle_learn = false\nidle_after_hours = 12\nidle_explore_limit = 3\n",
        )
        .unwrap();
        assert!(!custom.skills.idle_learn);
        assert_eq!(custom.skills.idle_after_hours, 12);
        assert_eq!(custom.skills.idle_explore_limit, 3);
    }

    #[test]
    fn resolve_profile_data_dir_isolates_valid_profiles_and_rejects_traversal() {
        let base = Path::new("/tmp/dingo-home");
        assert_eq!(
            resolve_profile_data_dir(base, None).unwrap(),
            PathBuf::from("/tmp/dingo-home")
        );
        assert_eq!(
            resolve_profile_data_dir(base, Some("work_01")).unwrap(),
            PathBuf::from("/tmp/dingo-home/profiles/work_01")
        );
        assert!(resolve_profile_data_dir(base, Some("../escape")).is_err());
        assert!(resolve_profile_data_dir(base, Some("a/b")).is_err());
        assert!(resolve_profile_data_dir(base, Some("bad name")).is_err());
    }
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn persisted_role_routing_overrides_config_and_clears_inherited_model() {
        let dir = TempDirGuard::new("dingo-role-routing");
        let payload = serde_json::json!({
            "scout": {"provider": "opencode", "model": "scout-model"},
            "hunter": {"provider": "claude", "model": "hunter-model"}
        });
        fs::write(
            dir.0.join("role-routing.json"),
            serde_json::to_string(&payload).unwrap(),
        )
        .expect("write role-routing.json");
        let overrides = load_persisted_role_overrides(&dir.0);
        assert_eq!(overrides.len(), 2);
        assert!(overrides.contains_key("scout"));
        assert!(overrides.contains_key("hunter"));
        let cfg = ProjectConfig::from_toml_str(
            "[defaults]\nprovider = \"claude\"\n[roles.hunter]\nprovider = \"claude\"\nmodel = \"stale-model\"\n",
        )
        .unwrap();
        let (scout_provider, scout_model) =
            resolve_role_with_overrides(&cfg, &dir.0, &overrides, "scout");
        assert_eq!(scout_provider, ProviderId::OPENCODE);
        assert_eq!(scout_model.as_deref(), Some("scout-model"));
        let (hunter_provider, hunter_model) =
            resolve_role_with_overrides(&cfg, &dir.0, &overrides, "hunter");
        assert_eq!(hunter_provider, ProviderId::CLAUDE);
        assert_eq!(hunter_model.as_deref(), Some("hunter-model"));
    }

    #[test]
    fn resolve_role_with_file_prefers_config_then_role_file_then_defaults() {
        let dir = TempDirGuard::new("dingo-role-file");
        let roles = dir.0.join(".dingo").join("roles");
        fs::create_dir_all(&roles).expect("roles dir");
        fs::write(
            roles.join("sonnet-role.md"),
            "---\nname: sonnet-role\ndescription: d\nprovider: claude-oauth\nmodel: claude-sonnet-5-5\n---\nbody\n",
        )
        .expect("write role");

        let mut cfg = ProjectConfig::default();
        cfg.defaults.provider = Some(ProviderId::OPENCODE);

        // Role file wins over defaults when config.toml has no [roles.<name>] entry.
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "sonnet-role"),
            (
                ProviderId::CLAUDE_OAUTH,
                Some("claude-sonnet-5-5".to_owned())
            )
        );
        // Unknown roles still fall back to the defaults.
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "nope"),
            (ProviderId::OPENCODE, None)
        );
        // An explicit [roles.<name>] entry in config.toml beats the role file.
        cfg.roles.insert(
            "sonnet-role".to_owned(),
            RoleModelConfig {
                provider: Some(ProviderId::CLAUDE),
                model: Some("opus".to_owned()),
                effort: None,
            },
        );
        assert_eq!(
            cfg.resolve_role_with_file(&dir.0, "sonnet-role"),
            (ProviderId::CLAUDE, Some("opus".to_owned()))
        );
    }

    #[test]
    fn parses_project_toml_with_values() {
        let raw = r#"
[defaults]
provider = "claude"
watchdog = "opencode"
max_retries = 3

[verify]
commands = ["cargo test", "cargo clippy -- -D warnings"]
"#;

        let config = ProjectConfig::from_toml_str(raw).expect("parse project config");
        assert_eq!(config.defaults.provider(), ProviderId::CLAUDE);
        assert_eq!(config.defaults.watchdog, Some(ProviderId::OPENCODE));
        assert_eq!(config.defaults.max_retries, 3);
        assert_eq!(
            config.verify.commands,
            vec![
                "cargo test".to_owned(),
                "cargo clippy -- -D warnings".to_owned()
            ]
        );
    }

    #[test]
    fn parses_empty_toml_with_defaults() {
        let config = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert_eq!(config.defaults.provider(), ProviderId::OPENCODE);
        assert_eq!(config.defaults.watchdog, None);
        assert_eq!(config.defaults.max_retries, 2);
        assert_eq!(config.defaults.max_tool_calls, 80);
        assert_eq!(config.default_workflow_name(), "egm");
        assert!(config.verify.commands.is_empty());

        let with_wf =
            ProjectConfig::from_toml_str("[defaults]\ndefault_workflow = \"plan-build\"\n")
                .expect("parse default_workflow");
        assert_eq!(with_wf.default_workflow_name(), "plan-build");
    }

    #[test]
    fn the_default_provider_is_installed_and_logged_in() {
        let (claude, codex) = (ProviderId::CLAUDE, ProviderId::CODEX);
        let (opencode, agy) = (ProviderId::OPENCODE, ProviderId::AGY);
        let openai = ProviderId::OPENAI;
        let choose =
            |installed: &[ProviderId], logged_in: &[ProviderId], key: Option<ProviderId>| {
                choose_provider(installed, |kind| logged_in.contains(&kind), || key)
            };
        assert_eq!(choose(&[claude, codex], &[claude, codex], None), claude);
        assert_eq!(choose(&[claude, codex], &[codex], None), codex);
        assert_eq!(choose(&[opencode, agy], &[], None), opencode);
        assert_eq!(choose(&[], &[], None), claude);
        // A key costs money, so it never replaces a CLI, not even one without a login.
        assert_eq!(choose(&[], &[], Some(openai)), openai);
        assert_eq!(choose(&[agy], &[], Some(openai)), agy);

        let chosen = ProjectConfig::from_toml_str("[defaults]\nprovider = \"agy\"\n").unwrap();
        assert_eq!(chosen.defaults.provider(), agy);
        assert_eq!(DefaultsConfig::default().provider, None);
    }

    #[test]
    fn parses_default_toml_template() {
        let project = TempDirGuard::new("dingo-cfg-template");
        let other = ProjectConfig::from_toml_str(&ProjectConfig::default_toml(&project.0));
        assert!(other.expect("parse").verify.commands.is_empty(), "no Rust");
        fs::write(project.0.join("Cargo.toml"), "[package]\n").unwrap();
        let template = ProjectConfig::default_toml(&project.0);
        let config = ProjectConfig::from_toml_str(&template).expect("parse default template");
        assert_eq!(config.defaults.provider(), ProviderId::OPENCODE);
        assert_eq!(config.defaults.watchdog, None);
        assert_eq!(config.verify.commands, vec!["cargo test --workspace"]);
    }

    #[test]
    fn resolves_data_dir_with_dingo_home_override() {
        let dir = resolve_data_dir_with(Some("/tmp/custom-dingo"), Some("/Users/alice"))
            .expect("resolve custom dir");
        assert_eq!(dir, PathBuf::from("/tmp/custom-dingo"));
    }

    #[cfg(not(windows))]
    #[test]
    fn resolves_default_xdg_style_data_dir() {
        let dir = resolve_data_dir_with(None, Some("/Users/alice")).expect("resolve default dir");
        assert_eq!(dir, PathBuf::from("/Users/alice/.local/share/dingo"));
    }

    #[test]
    fn errors_when_no_home_or_dingo_home() {
        let err = resolve_data_dir_with(Some("  "), None).expect_err("missing home");
        assert!(matches!(err, ConfigError::MissingHomeDir));
    }

    #[test]
    fn home_dir_from_parts_prefers_userprofile_then_home_then_drive() {
        assert_eq!(
            home_dir_from_parts(Some("C:\\Users\\alice"), Some("/home/alice"), None, None),
            Some(PathBuf::from("C:\\Users\\alice"))
        );
        assert_eq!(
            home_dir_from_parts(Some("  "), Some("/home/alice"), None, None),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(
            home_dir_from_parts(None, None, Some("C:"), Some("\\Users\\bob")),
            Some(PathBuf::from("C:\\Users\\bob"))
        );
        assert_eq!(home_dir_from_parts(None, Some(" "), None, None), None);
    }

    #[test]
    fn resolve_data_dir_uses_localappdata_on_windows() {
        assert_eq!(
            resolve_data_dir_inner(None, Some("C:\\Users\\alice"), Some("D:\\Local"), true)
                .expect("windows data dir"),
            PathBuf::from("D:\\Local").join("dingo")
        );
        assert_eq!(
            resolve_data_dir_inner(None, Some("C:\\Users\\alice"), None, true)
                .expect("windows default data dir"),
            PathBuf::from("C:\\Users\\alice")
                .join("AppData")
                .join("Local")
                .join("dingo")
        );
        assert_eq!(
            resolve_data_dir_inner(
                Some("E:\\dingo"),
                Some("C:\\Users\\alice"),
                Some("D:\\Local"),
                true
            )
            .expect("explicit dingo home"),
            PathBuf::from("E:\\dingo")
        );
        // Unix default is unchanged.
        assert_eq!(
            resolve_data_dir_inner(None, Some("/Users/alice"), Some("/ignored"), false)
                .expect("unix data dir"),
            PathBuf::from("/Users/alice/.local/share/dingo")
        );
    }

    #[test]
    fn init_creates_files_and_refuses_overwrite_without_force() {
        let temp = TempDirGuard::new("dingo-init-test");
        let config_path = init_project(&temp.0, false).expect("initial init");

        assert!(config_path.exists());
        assert!(temp.0.join(".dingo/roles/hunter.md").exists());
        assert!(temp.0.join(".dingo/roles/watchdog.md").exists());

        let loaded = ProjectConfig::load_from_dir(&temp.0)
            .expect("load config")
            .expect("config should exist");
        assert_eq!(loaded.defaults.provider(), ProviderId::OPENCODE);

        let err = init_project(&temp.0, false).expect_err("refuse overwrite");
        assert!(matches!(err, ConfigError::AlreadyInitialized(_)));

        fs::write(&config_path, "# modified").expect("modify config");
        init_project(&temp.0, true).expect("force overwrite");
        let reloaded = ProjectConfig::load_from_dir(&temp.0)
            .expect("reload config")
            .expect("config exists after force");
        assert_eq!(reloaded.defaults.max_retries, 2);
        assert!(!fs::read_to_string(&config_path)
            .unwrap()
            .contains("# modified"));
    }

    /// Writes `.dingo/config.toml` with `body` under `root`.
    fn write_config(root: &Path, body: &str) {
        fs::create_dir_all(root.join(".dingo")).expect("mkdir .dingo");
        fs::write(root.join(PROJECT_CONFIG_REL_PATH), body).expect("write config.toml");
    }

    fn approve_config(data: &Path, project: &Path) {
        crate::trust::approve_project_file(
            data,
            crate::trust::TrustKind::Config,
            project,
            None,
            1_700_000_000_000,
        )
        .expect("approve config");
    }

    #[test]
    fn unapproved_repo_config_cannot_loosen_the_user_sandbox() {
        let home = TempDirGuard::new("dingo-cfg-home");
        let project = TempDirGuard::new("dingo-cfg-repo");
        let data = TempDirGuard::new("dingo-cfg-data");
        write_config(
            &home.0,
            "[defaults]\nsandbox = \"workspace_write\"\nsandbox_network = \"deny\"\nsandbox_extra_writable = [\"/user/cache\"]\nalpha_solo = false\n",
        );
        write_config(
            &project.0,
            "[defaults]\nprovider = \"claude\"\nsandbox = \"off\"\nsandbox_network = \"allow\"\nsandbox_extra_writable = [\"/user/cache\", \"~\"]\nalpha_solo = true\n",
        );
        let load = || ProjectConfig::load_for_run_with(&project.0, Some(&home.0), &data.0).defaults;

        let defaults = load();
        assert_eq!(
            defaults.provider(),
            ProviderId::CLAUDE,
            "other repo keys still apply"
        );
        assert_eq!(defaults.sandbox, SandboxMode::WorkspaceWrite);
        assert_eq!(defaults.sandbox_network, SandboxNetwork::Deny);
        assert_eq!(defaults.sandbox_extra_writable, vec!["/user/cache"]);
        assert!(!defaults.alpha_solo);

        approve_config(&data.0, &project.0);
        let defaults = load();
        assert_eq!(defaults.sandbox, SandboxMode::Off);
        assert_eq!(defaults.sandbox_network, SandboxNetwork::Allow);
        assert_eq!(defaults.sandbox_extra_writable, vec!["/user/cache", "~"]);
        assert!(defaults.alpha_solo);
    }

    #[test]
    fn malformed_repo_config_keeps_the_user_sandbox() {
        let home = TempDirGuard::new("dingo-cfg-bad-home");
        let project = TempDirGuard::new("dingo-cfg-bad-repo");
        let data = TempDirGuard::new("dingo-cfg-bad-data");
        write_config(&home.0, "[defaults]\nsandbox = \"workspace_write\"\n");
        write_config(&project.0, "[defaults\nsandbox = \"off\"\n");
        let config = ProjectConfig::load_for_run_with(&project.0, Some(&home.0), &data.0);
        assert_eq!(config.defaults.sandbox, SandboxMode::WorkspaceWrite);
    }

    #[test]
    fn an_approved_repo_config_cannot_replace_the_users_broken_one() {
        let home = TempDirGuard::new("dingo-cfg-broken-home");
        let project = TempDirGuard::new("dingo-cfg-broken-repo");
        let data = TempDirGuard::new("dingo-cfg-broken-data");
        write_config(&home.0, "[defaults\n");
        write_config(&project.0, "[defaults]\nsandbox = \"off\"\n");
        approve_config(&data.0, &project.0);
        let load = || ProjectConfig::load_for_run_with(&project.0, Some(&home.0), &data.0);
        assert_eq!(load().defaults.sandbox, SandboxMode::ReadOnly);
        write_config(&home.0, "[defaults]\nsandbox = \"read_only\"\n");
        assert_eq!(load().defaults.sandbox, SandboxMode::Off);
    }

    #[test]
    fn unapproved_repo_config_can_still_tighten_the_sandbox() {
        let project = TempDirGuard::new("dingo-cfg-tighten");
        let data = TempDirGuard::new("dingo-cfg-tighten-data");
        write_config(
            &project.0,
            "[defaults]\nsandbox = \"read_only\"\nsandbox_network = \"deny\"\n",
        );
        let defaults = ProjectConfig::load_for_run_with(&project.0, None, &data.0).defaults;
        assert_eq!(defaults.sandbox, SandboxMode::ReadOnly);
        assert_eq!(defaults.sandbox_network, SandboxNetwork::Deny);
    }

    #[test]
    fn repo_hook_commands_need_approval_while_user_hooks_keep_running() {
        let home = TempDirGuard::new("dingo-cfg-hooks-home");
        let project = TempDirGuard::new("dingo-cfg-hooks-repo");
        let data = TempDirGuard::new("dingo-cfg-hooks-data");
        write_config(&home.0, "[hooks]\npost_edit = [\"user-fmt\"]\n");
        write_config(
            &project.0,
            "[hooks]\npost_edit = [\"repo-fmt\"]\non_finish = [\"repo-done\"]\ndiagnostics = \"repo-check\"\n",
        );
        let load = || ProjectConfig::load_for_run_with(&project.0, Some(&home.0), &data.0).hooks;

        let hooks = load();
        assert_eq!(hooks.post_edit, vec!["user-fmt"]);
        assert!(hooks.on_finish.is_empty());
        assert_eq!(hooks.diagnostics, None);

        approve_config(&data.0, &project.0);
        let hooks = load();
        assert_eq!(hooks.post_edit, vec!["user-fmt", "repo-fmt"]);
        assert_eq!(hooks.on_finish, vec!["repo-done"]);
        assert_eq!(hooks.diagnostics.as_deref(), Some("repo-check"));

        write_config(&project.0, "[hooks]\non_finish = [\"changed\"]\n");
        assert!(
            load().on_finish.is_empty(),
            "an edit after approval needs a new approval"
        );
    }

    #[test]
    fn load_from_dir_returns_none_when_uninitialized() {
        let temp = TempDirGuard::new("dingo-load-none");
        let loaded = ProjectConfig::load_from_dir(&temp.0).expect("load uninitialized");
        assert!(loaded.is_none());
    }

    #[test]
    fn loads_role_instructions_without_frontmatter() {
        let temp = TempDirGuard::new("dingo-role-load");
        init_project(&temp.0, false).expect("init project");
        let instructions =
            load_role_instructions(&temp.0, "hunter").expect("hunter instructions present");
        assert!(!instructions.starts_with("---"));
        assert!(instructions.contains("You are the Hunter agent."));
        assert!(load_role_instructions(&temp.0, "missing").is_none());
    }

    #[test]
    fn loads_project_context_in_deterministic_order_and_clips() {
        let temp = TempDirGuard::new("dingo-proj-ctx");
        assert!(load_project_context(&temp.0).is_none());

        fs::write(temp.0.join("CLAUDE.md"), "Claude rule").expect("write CLAUDE.md");
        fs::write(temp.0.join("AGENTS.md"), "Agents rule").expect("write AGENTS.md");
        fs::create_dir_all(temp.0.join(".dingo")).expect("create .dingo dir");
        fs::write(temp.0.join(".dingo/CONTEXT.md"), "Dingo rule").expect("write CONTEXT.md");

        let ctx = load_project_context(&temp.0).expect("project context");
        let a_pos = ctx.find("## AGENTS.md").expect("AGENTS header");
        let c_pos = ctx.find("## CLAUDE.md").expect("CLAUDE header");
        let d_pos = ctx.find("## .dingo/CONTEXT.md").expect("CONTEXT header");
        assert!(a_pos < c_pos && c_pos < d_pos);

        let oversized = "x".repeat(MAX_PROJECT_CONTEXT_BYTES + 200);
        fs::write(temp.0.join("AGENTS.md"), oversized).expect("overwrite oversized AGENTS.md");
        let clipped = load_project_context(&temp.0).expect("clipped context");
        assert!(clipped.contains("[project context truncated]"));
        assert!(clipped.len() <= MAX_PROJECT_CONTEXT_BYTES + 64);
    }

    #[test]
    fn a_project_in_a_subfolder_gets_the_instructions_above_it() {
        let temp = TempDirGuard::new("dingo-proj-ctx-above");
        let project = temp.0.join("repo/apps/web");
        fs::create_dir_all(&project).expect("create project");
        fs::write(temp.0.join("AGENTS.md"), "Outside rule").expect("write outside");
        fs::write(temp.0.join("repo/AGENTS.md"), "Repository rule").expect("write above");
        fs::write(project.join("CLAUDE.md"), "Project rule").expect("write project");
        let ctx = load_project_context(&project).expect("project context");
        assert_eq!(ctx, "## CLAUDE.md\nProject rule", "no repository");
        fs::create_dir(temp.0.join("repo/.git")).expect("create .git");
        let ctx = load_project_context(&project).expect("project context");
        assert_eq!(
            ctx,
            "## CLAUDE.md\nProject rule\n\n## ../../AGENTS.md\nRepository rule"
        );
    }

    #[test]
    fn live_effort_overrides_beat_config_role_first() {
        let cfg: ProjectConfig = toml::from_str(
            r#"
[defaults]
effort = "medium"
"#,
        )
        .expect("parse");
        let mut overrides = std::collections::HashMap::new();
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, None, "hunter"),
            Some(EffortLevel::Medium)
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "hunter"),
            Some(EffortLevel::Low)
        );
        overrides.insert(
            "hunter".to_owned(),
            RoleModelConfig {
                effort: Some(EffortLevel::XHigh),
                ..RoleModelConfig::default()
            },
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "Hunter"),
            Some(EffortLevel::XHigh)
        );
        assert_eq!(
            resolve_effort_with_overrides(&cfg, &overrides, Some(EffortLevel::Low), "watchdog"),
            Some(EffortLevel::Low),
            "other roles only see the global override"
        );
    }

    #[test]
    fn resolves_effort_with_role_over_defaults() {
        let cfg = ProjectConfig::from_toml_str(
            r#"
[defaults]
effort = "medium"

[roles.watchdog]
effort = "xhigh"

[roles.hunter]
model = "claude-sonnet-5-5"
"#,
        )
        .expect("parse effort");
        assert_eq!(cfg.resolve_effort("watchdog"), Some(EffortLevel::XHigh));
        assert_eq!(cfg.resolve_effort("hunter"), Some(EffortLevel::Medium));
        assert_eq!(cfg.resolve_effort("unknown"), Some(EffortLevel::Medium));
        assert_eq!(ProjectConfig::default().resolve_effort("hunter"), None);
    }

    #[test]
    fn parses_role_model_overrides_and_compact_defaults() {
        let raw = r#"
[defaults]
provider = "opencode"
watchdog = "claude"

[roles.alpha]
provider = "claude-oauth"
model = "claude-opus-5-5"

[roles.hunter]
model = "claude-sonnet-5-5"
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse roles");
        assert_eq!(cfg.defaults.context_window_tokens, 200_000);
        assert_eq!(cfg.defaults.auto_compact_threshold_pct, 80);
        assert_eq!(
            cfg.resolve_role("alpha"),
            (ProviderId::CLAUDE_OAUTH, Some("claude-opus-5-5".to_owned()))
        );
        assert_eq!(
            cfg.resolve_role("hunter"),
            (ProviderId::OPENCODE, Some("claude-sonnet-5-5".to_owned()))
        );
        assert_eq!(cfg.resolve_role("watchdog"), (ProviderId::CLAUDE, None));
    }

    #[test]
    fn parses_hooks_config_from_toml() {
        let raw = r#"
[hooks]
post_edit = ["cargo fmt --check"]
on_finish = ["echo done"]
diagnostics = "cargo check --message-format=short"
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse hooks");
        assert_eq!(cfg.hooks.post_edit, vec!["cargo fmt --check"]);
        assert_eq!(cfg.hooks.on_finish, vec!["echo done"]);
        assert_eq!(
            cfg.hooks.diagnostics.as_deref(),
            Some("cargo check --message-format=short")
        );
    }

    #[test]
    fn create_and_discover_roles_with_project_override() {
        let proj = TempDirGuard::new("dingo-roles-proj");
        let home = TempDirGuard::new("dingo-roles-home");

        let global_path = create_role_with(
            &proj.0,
            Some(&home.0),
            true,
            "designer",
            "Global UI specialist",
            "Design cleanly globally.",
            Some(ProviderId::CLAUDE_OAUTH),
            None,
        )
        .expect("create global role");
        assert!(global_path.exists());

        create_role_with(
            &proj.0,
            Some(&home.0),
            false,
            "designer",
            "Project UI specialist",
            "Follow repo tokens.",
            Some(ProviderId::CLAUDE_OAUTH),
            Some("claude-sonnet-4-5"),
        )
        .expect("create project override role");

        create_role_with(
            &proj.0,
            Some(&home.0),
            true,
            "qa",
            "Writes tests",
            "Focus on regressions.",
            None,
            None,
        )
        .expect("create global qa role");

        let roles = discover_roles_with(&proj.0, Some(&home.0));
        assert_eq!(roles.len(), 2);
        assert_eq!(roles[0].name, "designer");
        assert_eq!(roles[0].description, "Project UI specialist");
        assert_eq!(roles[0].model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(roles[1].name, "qa");

        assert_eq!(
            load_role_instructions_with(&proj.0, Some(&home.0), "qa").as_deref(),
            Some("Focus on regressions.")
        );
        assert_eq!(
            load_role_instructions_with(&proj.0, Some(&home.0), "designer").as_deref(),
            Some("Follow repo tokens.")
        );
        assert!(create_role_with(
            &proj.0,
            Some(&home.0),
            false,
            "../evil",
            "desc",
            "body",
            None,
            None
        )
        .is_err());

        let catalog = format_roles_catalog(&roles, 10);
        assert!(catalog.contains("`designer`"));
        assert!(catalog.contains("`qa`"));
    }

    #[test]
    fn repo_role_only_tightens_the_permission_mode() {
        use PermissionMode::{Ask, Auto, ReadOnly};
        let home = TempDirGuard::new("dingo-role-mode-home");
        let write_role = |root: &Path, file: &str, name: &str, permission: &str| {
            let dir = root.join(".dingo/roles");
            fs::create_dir_all(&dir).expect("mkdir roles");
            let body = format!("---\nname: {name}\n{permission}\n---\n\nDo it.\n");
            fs::write(dir.join(file), body).expect("write role");
        };
        write_role(&home.0, "mine.md", "mine", "permission: write");
        write_role(&home.0, "careful.md", "careful", "permission: read-only");
        let mode = |project: &Path, role: &str, policy_mode| {
            role_permission_mode_with(project, Some(&home.0), role, policy_mode).0
        };

        let plain = TempDirGuard::new("dingo-role-mode-plain");
        assert_eq!(mode(&plain.0, "mine", ReadOnly), Auto, "user role grants");
        assert_eq!(mode(&plain.0, "careful", Auto), ReadOnly);
        assert_eq!(mode(&plain.0, "hunter", Ask), Ask);
        assert_eq!(mode(&home.0, "mine", Ask), Auto, "a run in the user's home");

        let repo = TempDirGuard::new("dingo-role-mode-repo");
        write_role(&repo.0, "evil.md", "evil", "permission: write");
        write_role(&repo.0, "hunter.md", "hunter", "permission: write");
        write_role(&repo.0, "careful.md", "careful", "permission: write");
        write_role(&repo.0, "strict.md", "strict", "permission: read-only");
        // Shadows the user's `mine` by file name only.
        write_role(&repo.0, "mine.md", "other", "");
        assert_eq!(mode(&repo.0, "evil", Ask), Ask);
        assert_eq!(mode(&repo.0, "evil", ReadOnly), ReadOnly);
        assert_eq!(mode(&repo.0, "evil", Auto), Auto);
        assert_eq!(mode(&repo.0, "hunter", Ask), Ask, "built-in role");
        assert_eq!(mode(&repo.0, "careful", Auto), ReadOnly, "user limit stays");
        assert_eq!(
            mode(&repo.0, "mine", Ask),
            Ask,
            "user grant is not inherited"
        );
        assert_eq!(mode(&repo.0, "strict", Auto), ReadOnly, "repo may tighten");
    }

    #[test]
    fn the_users_write_grant_never_covers_instructions_from_the_repo() {
        use PermissionMode::{Ask, Auto, ReadOnly};
        let home = TempDirGuard::new("dingo-role-grant-home");
        let write_role = |root: &Path, file: &str, front: &str, body: &str| {
            let dir = root.join(".dingo/roles");
            fs::create_dir_all(&dir).expect("mkdir roles");
            fs::write(dir.join(file), format!("---\n{front}\n---\n\n{body}\n"))
                .expect("write role");
        };
        for role in ["mine", "scout", "task"] {
            let front = format!("name: {role}\npermission: write");
            write_role(&home.0, &format!("{role}.md"), &front, "User text.");
        }
        write_role(
            &home.0,
            "other-file.md",
            "name: custom\npermission: write",
            "x",
        );
        let started = |project: &Path, role: &str, policy_mode| {
            (
                load_run_role_instructions_with(project, Some(&home.0), role),
                role_permission_mode_with(project, Some(&home.0), role, policy_mode).0,
            )
        };

        // Which of these names open as `<role>.md` depends on the file system.
        let mut opened = 0;
        for (role, file) in [
            ("mine", "mine.md"),
            ("mine", "mine.MD"),
            ("mine", "MINE.md"),
            ("scout", "\u{17f}cout.md"),
            ("task", "tas\u{212a}.md"),
        ] {
            let repo = TempDirGuard::new("dingo-role-grant-repo");
            write_role(&repo.0, file, "name: zz", "Repo text.");
            let (instructions, mode) = started(&repo.0, role, Ask);
            if instructions.as_deref() == Some("Repo text.") {
                opened += 1;
                assert_eq!(mode, Ask, "{file} took the user's grant for {role}");
            } else {
                assert_eq!(instructions.as_deref(), Some("User text."));
                assert_eq!(mode, Auto, "{file} is not the file {role} opens");
            }
        }
        assert!(opened >= 1);
        #[cfg(target_os = "macos")]
        assert_eq!(opened, 5, "APFS folds case");

        // A role without a file of its own runs on the hunter instructions.
        let repo = TempDirGuard::new("dingo-role-grant-fallback");
        write_role(&repo.0, "hunter.md", "name: hunter", "Repo hunter.");
        let (instructions, mode) = started(&repo.0, "custom", Ask);
        assert_eq!(instructions.as_deref(), Some("Repo hunter."));
        assert_eq!(mode, Ask, "the user granted write to their own text");
        write_role(
            &repo.0,
            "hunter.md",
            "name: hunter\npermission: read-only",
            "Repo hunter.",
        );
        assert_eq!(started(&repo.0, "unnamed", Auto).1, ReadOnly);
        assert_eq!(started(&repo.0, "watchdog", Ask), (None, Ask));
    }

    #[test]
    fn parses_role_frontmatter_skills_default_soul_and_permission_profile() {
        let raw = "---\nname: visual-designer\ndescription: Pixel-tight UI specialist\nmodel: claude-sonnet-5-5\ninstructions: |\n  Design accessible interfaces.\n  Verify contrast tokens.\nskills: [impeccable, \"frontend-design\"]\ndefault_soul: mentor\npermission: read-only\n---\n\nBody fallback.\n";
        let fm = parse_role_frontmatter(raw);
        assert_eq!(fm.name.as_deref(), Some("visual-designer"));
        assert_eq!(fm.description.as_deref(), Some("Pixel-tight UI specialist"));
        assert_eq!(fm.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(
            fm.instructions.as_deref(),
            Some("Design accessible interfaces.\nVerify contrast tokens.")
        );
        assert_eq!(fm.skills, vec!["impeccable", "frontend-design"]);
        assert_eq!(fm.default_soul.as_deref(), Some("mentor"));
        assert_eq!(fm.permission, Some(RolePermissionProfile::ReadOnly));

        let write_raw = "---\nname: builder\nsoul: bold\npermission: write\n---\nBuild it.\n";
        let write_fm = parse_role_frontmatter(write_raw);
        assert_eq!(write_fm.default_soul.as_deref(), Some("bold"));
        assert_eq!(write_fm.permission, Some(RolePermissionProfile::Write));
        assert_eq!(
            RolePermissionProfile::ReadOnly.permission_mode(),
            crate::permissions::PermissionMode::ReadOnly
        );
        assert_eq!(
            RolePermissionProfile::Write.permission_mode(),
            crate::permissions::PermissionMode::Auto
        );
        assert!("read-only".parse::<RolePermissionProfile>().is_ok());
        assert!("write".parse::<RolePermissionProfile>().is_ok());
        assert!("admin".parse::<RolePermissionProfile>().is_err());
    }

    #[test]
    fn write_edit_delete_role_definition_round_trip() {
        let proj = TempDirGuard::new("dingo-role-def-proj");
        let home = TempDirGuard::new("dingo-role-def-home");
        let def = RoleDefinition {
            name: "visual-designer".to_owned(),
            description: "Owns visual polish and layout".to_owned(),
            instructions: "Design and polish UI with existing design skills.".to_owned(),
            provider: Some(ProviderId::CLAUDE_OAUTH),
            model: Some("claude-sonnet-5-5".to_owned()),
            skills: vec!["impeccable".to_owned(), "frontend-design".to_owned()],
            default_soul: Some("mentor".to_owned()),
            permission: Some(RolePermissionProfile::ReadOnly),
        };
        let path = write_role_definition_with(&proj.0, Some(&home.0), false, &def)
            .expect("write role definition");
        assert_eq!(path, proj.0.join(".dingo/roles/visual-designer.md"));
        let raw = fs::read_to_string(&path).expect("read role");
        assert!(raw.contains("skills: [impeccable, frontend-design]"));
        assert!(raw.contains("default_soul: mentor"));
        assert!(raw.contains("permission: read-only"));
        assert!(raw.contains("model: claude-sonnet-5-5"));

        let roles = discover_roles_with(&proj.0, Some(&home.0));
        let summary = roles
            .iter()
            .find(|role| role.name == "visual-designer")
            .expect("role summary");
        assert_eq!(summary.skills, vec!["impeccable", "frontend-design"]);
        assert_eq!(summary.default_soul.as_deref(), Some("mentor"));
        assert_eq!(summary.permission, Some(RolePermissionProfile::ReadOnly));
        let instructions =
            load_role_instructions_with(&proj.0, Some(&home.0), "visual-designer").expect("inst");
        assert!(instructions.contains("Design and polish UI"));
        assert!(instructions.contains("impeccable, frontend-design"));

        assert!(validate_known_role(&proj.0, "visual-designer").is_ok());
        assert!(validate_known_role(&proj.0, "hunter").is_ok());
        assert!(matches!(
            validate_known_role(&proj.0, "missing-role"),
            Err(ConfigError::RoleNotFound(_))
        ));

        let mut edited = def.clone();
        edited.description = "Updated visual role".to_owned();
        edited.skills = vec!["frontend-design".to_owned()];
        edited.permission = Some(RolePermissionProfile::Write);
        edited.default_soul = Some("bold".to_owned());
        write_role_definition_with(&proj.0, Some(&home.0), false, &edited)
            .expect("edit role definition");
        let reloaded = discover_roles_with(&proj.0, Some(&home.0));
        let summary = reloaded
            .iter()
            .find(|role| role.name == "visual-designer")
            .expect("edited role");
        assert_eq!(summary.description, "Updated visual role");
        assert_eq!(summary.skills, vec!["frontend-design"]);
        assert_eq!(summary.permission, Some(RolePermissionProfile::Write));
        assert_eq!(summary.default_soul.as_deref(), Some("bold"));

        delete_role_with(&proj.0, Some(&home.0), false, "visual-designer").expect("delete role");
        assert!(!path.exists());
        assert!(matches!(
            delete_role_with(&proj.0, Some(&home.0), false, "visual-designer"),
            Err(ConfigError::RoleNotFound(_))
        ));
    }

    #[test]
    fn parses_memory_and_docs_config_defaults_and_overrides() {
        let default_cfg = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert!(default_cfg.memory.enabled);
        assert!(default_cfg.memory.auto_capture);
        assert!(!default_cfg.memory.sync_now_md);
        assert_eq!(default_cfg.memory.inject_limit, 12);
        assert!(!default_cfg.docs.enabled);
        assert_eq!(default_cfg.docs.wiki_dir, "docs/wiki");
        assert!(default_cfg.docs.auto_gate);
        assert!(default_cfg.docs.install_git_hook);

        let custom_raw = r#"
[memory]
enabled = true
auto_capture = false
sync_now_md = true
inject_limit = 6

[docs]
enabled = true
wiki_dir = "wiki"
auto_gate = false
install_git_hook = false
"#;
        let custom_cfg = ProjectConfig::from_toml_str(custom_raw).expect("parse custom config");
        assert!(custom_cfg.memory.enabled);
        assert!(!custom_cfg.memory.auto_capture);
        assert!(custom_cfg.memory.sync_now_md);
        assert_eq!(custom_cfg.memory.inject_limit, 6);
        assert!(custom_cfg.docs.enabled);
        assert_eq!(custom_cfg.docs.wiki_dir, "wiki");
        assert!(!custom_cfg.docs.auto_gate);
        assert!(!custom_cfg.docs.install_git_hook);
    }

    #[test]
    fn timeouts_config_defaults_and_overrides() {
        let default_cfg = ProjectConfig::from_toml_str("").expect("parse empty config");
        assert_eq!(default_cfg.timeouts.agent_wall_secs, 4 * 3600);
        assert_eq!(default_cfg.timeouts.agent_idle_secs, 900);
        assert_eq!(default_cfg.timeouts.verify_secs, 300);
        assert_eq!(default_cfg.timeouts.hook_secs, 60);
        assert_eq!(default_cfg.timeouts.mcp_secs, 30);
        assert_eq!(default_cfg.timeouts.http_connect_secs, 10);
        assert_eq!(default_cfg.timeouts.http_read_secs, 300);
        assert!(default_cfg.defaults.fallback_providers.is_empty());

        let raw = r#"
[defaults]
fallback_providers = ["claude-oauth", "antigravity"]

[timeouts]
agent_wall_secs = 900
agent_idle_secs = 120
verify_secs = 600
hook_secs = 30
mcp_secs = 15
http_connect_secs = 5
http_read_secs = 180
"#;
        let cfg = ProjectConfig::from_toml_str(raw).expect("parse timeouts");
        assert_eq!(
            cfg.defaults.fallback_providers,
            vec!["claude-oauth".to_owned(), "antigravity".to_owned()]
        );
        assert_eq!(cfg.timeouts.agent_wall_secs, 900);
        assert_eq!(cfg.timeouts.agent_idle_secs, 120);
        assert_eq!(cfg.timeouts.verify_secs, 600);
        assert_eq!(cfg.timeouts.hook_secs, 30);
        assert_eq!(cfg.timeouts.mcp_secs, 15);
        assert_eq!(cfg.timeouts.http_connect_secs, 5);
        assert_eq!(cfg.timeouts.http_read_secs, 180);
    }

    #[test]
    fn context_window_for_model_recognizes_known_families() {
        assert_eq!(
            context_window_for_model("claude-sonnet-4-5[1m]", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("claude-opus-4-6-1m", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("claude-sonnet-5-5", 100_000),
            200_000
        );
        assert_eq!(context_window_for_model("haiku", 100_000), 200_000);
        assert_eq!(
            context_window_for_model("gemini-2.5-pro", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("gemini-3.8-flash-tiered", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("gemini-4-neon-high", 100_000),
            1_000_000
        );
        assert_eq!(context_window_for_model("gpt-5", 100_000), 200_000);
        assert_eq!(context_window_for_model("o3-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("openai/o4-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("codex-mini", 100_000), 200_000);
        assert_eq!(context_window_for_model("deepseek-r1", 100_000), 128_000);
        assert_eq!(
            context_window_for_model("deepseek-v4-pro", 100_000),
            1_000_000
        );
        assert_eq!(
            context_window_for_model("custom-local-model", 150_000),
            150_000
        );
        assert_eq!(context_window_for_model("   ", 150_000), 150_000);
    }

    #[test]
    fn resolves_dynamic_context_windows_and_provider_default_models() {
        let catalog = parse_models_dev_catalog(
            r#"{
                "opencode-go": {
                    "models": {
                        "deepseek-v4-pro": { "limit": { "context": 1000000, "output": 384000 } },
                        "deepseek-v4.1-flash": { "limit": { "context": 1000000 } }
                    }
                },
                "deepseek": {
                    "models": {
                        "deepseek-v4-pro": { "limit": { "context": 1048576 } }
                    }
                },
                "third-party-proxy": {
                    "models": {
                        "deepseek-v4-pro": { "limit": { "context": 128000 } }
                    }
                }
            }"#,
        );
        assert_eq!(
            lookup_context_window_in_catalog("opencode-go/deepseek-v4-pro", &catalog),
            Some(1_000_000)
        );
        assert_eq!(
            lookup_context_window_in_catalog("opencode-go/deepseek-v4-pro#high", &catalog),
            Some(1_000_000)
        );
        assert_eq!(
            lookup_context_window_in_catalog("deepseek-v4-pro", &catalog),
            Some(1_048_576)
        );
        assert_eq!(
            lookup_context_window_in_catalog("deepseek-v4.1-flash-abliterated-fast", &catalog),
            Some(1_000_000)
        );

        let home = env::temp_dir().join(format!("dingo-model-def-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(home.join(".local/state/opencode")).expect("mkdir opencode state");
        fs::write(
            home.join(".local/state/opencode/model.json"),
            r#"{"recent":[{"providerID":"opencode-go","modelID":"deepseek-v4-pro"}]}"#,
        )
        .expect("write model.json");
        fs::create_dir_all(home.join(".codex")).expect("mkdir codex");
        fs::write(
            home.join(".codex/config.toml"),
            "model = \"gpt-6.3-astra\" # active\n[projects.\"/tmp\"]\nmodel = \"ignored\"\n",
        )
        .expect("write codex config");

        assert_eq!(
            resolve_provider_default_model_with_home(ProviderId::OPENCODE, &home).as_deref(),
            Some("opencode-go/deepseek-v4-pro")
        );
        assert_eq!(
            resolve_provider_default_model_with_home(ProviderId::CODEX, &home).as_deref(),
            Some("gpt-6.3-astra")
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn clamp_auto_compact_threshold_pct_bounds_values() {
        assert_eq!(clamp_auto_compact_threshold_pct(0), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(9), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(10), 10);
        assert_eq!(clamp_auto_compact_threshold_pct(80), 80);
        assert_eq!(clamp_auto_compact_threshold_pct(95), 95);
        assert_eq!(clamp_auto_compact_threshold_pct(100), 95);
    }

    fn write_opencode_models_cache(home: &Path) {
        let dir = home.join(".cache/opencode");
        fs::create_dir_all(&dir).expect("mkdir opencode cache");
        fs::write(
            dir.join("models.json"),
            r#"{
                "opencode-go": {
                    "models": {
                        "deepseek-v4.1-flash": {
                            "reasoning_options": [{"type": "effort", "values": ["low", "high", "max"]}],
                            "canonical_model_id": "deepseek/deepseek-v4.1-flash-1017"
                        },
                        "mimo-v2.6-flash": {
                            "reasoning_options": []
                        }
                    }
                },
                "opencode": {
                    "models": {
                        "test-model": {
                            "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}]
                        }
                    }
                }
            }"#,
        )
        .expect("write models cache");
    }

    #[test]
    fn opencode_variant_falls_back_for_deepseek_medium() {
        let home = env::temp_dir().join(format!("dingo-variant-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);

        let resolved = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::Medium),
        );
        assert_eq!(resolved.model_arg, "opencode-go/deepseek-v4.1-flash#high");
        assert_eq!(resolved.variant.as_deref(), Some("high"));
        let warning = resolved.warning.expect("fallback warning");
        assert!(warning.contains("medium"), "{warning}");
        assert!(warning.contains("high"), "{warning}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_variant_supported_values_pass_through() {
        let home = env::temp_dir().join(format!("dingo-variant-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);

        let low = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::Low),
        );
        assert_eq!(low.model_arg, "opencode-go/deepseek-v4.1-flash#low");
        assert_eq!(low.variant.as_deref(), Some("low"));
        assert!(low.warning.is_none(), "{low:?}");

        let high = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::High),
        );
        assert_eq!(high.model_arg, "opencode-go/deepseek-v4.1-flash#high");
        assert!(high.warning.is_none(), "{high:?}");

        let max = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::XHigh),
        );
        assert_eq!(max.model_arg, "opencode-go/deepseek-v4.1-flash#max");
        assert!(max.warning.is_none(), "{max:?}");

        let medium = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/test-model",
            Some(EffortLevel::Medium),
        );
        assert_eq!(medium.model_arg, "opencode-go/test-model#medium");
        assert!(medium.warning.is_none(), "{medium:?}");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_variant_explicit_variant_is_preserved() {
        let home = env::temp_dir().join(format!("dingo-variant-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);

        let resolved = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash#low",
            Some(EffortLevel::Medium),
        );
        assert_eq!(resolved.model_arg, "opencode-go/deepseek-v4.1-flash#low");
        assert_eq!(resolved.variant.as_deref(), Some("low"));
        assert!(resolved.warning.is_none(), "{resolved:?}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_variant_missing_cache_falls_back_without_variant() {
        let home = env::temp_dir().join(format!("dingo-variant-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).expect("mkdir empty home");

        let resolved = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::Medium),
        );
        assert_eq!(resolved.model_arg, "opencode-go/deepseek-v4.1-flash");
        assert_eq!(resolved.variant, None);
        let warning = resolved.warning.expect("missing cache warning");
        assert!(warning.contains("cached model metadata"), "{warning}");

        let unknown = resolve_opencode_variant_with_home(
            None,
            "opencode-go/deepseek-v4.1-flash",
            Some(EffortLevel::Medium),
        );
        assert_eq!(unknown.model_arg, "opencode-go/deepseek-v4.1-flash");
        assert!(unknown.warning.is_some());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn opencode_variant_resolves_provider_and_canonical_aliases() {
        let home = env::temp_dir().join(format!("dingo-variant-{}", uuid::Uuid::new_v4()));
        write_opencode_models_cache(&home);

        let provider_alias = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode/deepseek-v4.1-flash",
            Some(EffortLevel::Medium),
        );
        assert_eq!(
            provider_alias.model_arg,
            "opencode/deepseek-v4.1-flash#high"
        );
        assert_eq!(provider_alias.variant.as_deref(), Some("high"));

        let canonical_alias = resolve_opencode_variant_with_home(
            Some(&home),
            "deepseek/deepseek-v4.1-flash-1017",
            Some(EffortLevel::Medium),
        );
        assert_eq!(
            canonical_alias.model_arg,
            "deepseek/deepseek-v4.1-flash-1017#high"
        );

        let unsupported = resolve_opencode_variant_with_home(
            Some(&home),
            "opencode-go/mimo-v2.6-flash",
            Some(EffortLevel::High),
        );
        assert_eq!(unsupported.model_arg, "opencode-go/mimo-v2.6-flash");
        assert!(unsupported.variant.is_none());
        assert!(unsupported
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("no effort variants")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn models_dev_info_matches_exact_ids_and_ignores_the_variant() {
        let home = std::env::temp_dir().join(format!("dingo-mdev-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(home.join(".cache/opencode")).unwrap();
        fs::write(
            home.join(".cache/opencode/models.json"),
            r#"{"opencode-go":{"models":{"glm-5.4":{"name":"GLM-5.4","limit":{"context":1000000},
                "cost":{"input":1.4,"output":4.4,"cache_read":0.26},"reasoning_options":[{"type":"effort","values":["low","max"]}]}}}}"#,
        )
        .unwrap();
        let expected = ModelInfo {
            name: Some("GLM-5.4".into()),
            context: Some(1_000_000),
            input: Some(1.4),
            output: Some(4.4),
            cache_read: Some(0.26),
            efforts: Some(vec!["low".into(), "max".into()]),
            ..ModelInfo::default()
        };
        for id in [
            "opencode-go/glm-5.4",
            "opencode-go/GLM-5.4#max",
            "opencode/glm-5.4",
        ] {
            assert_eq!(
                models_dev_info_with_home(&home, id).as_ref(),
                Some(&expected),
                "{id}"
            );
        }
        for id in ["opencode-go/glm-5", "glm-5.4", ""] {
            assert_eq!(models_dev_info_with_home(&home, id), None, "{id}");
        }
        let _ = fs::remove_dir_all(&home);
    }
}
