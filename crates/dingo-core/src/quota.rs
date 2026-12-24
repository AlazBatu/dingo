//! Live model discovery (`fetchAvailableModels`, `opencode models`) and multi-provider
//! 5-hour / 7-day / per-model quota & local token tracking.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::CliKind;
use crate::antigravity_client;
use crate::config::user_home_dir;
use crate::process::{run_command_capture, RunCommandOptions};
use crate::providers::{resolve_antigravity_token, resolve_claude_tokens};
use crate::store::{now_ms, SqliteStore};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const FIVE_HOURS_MS: i64 = 5 * 3_600 * 1_000;
const SEVEN_DAYS_MS: i64 = 7 * 86_400 * 1_000;
const CLI_DISCOVERY_WALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Discovered model metadata and optional remaining quota percentage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelQuotaInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub remaining_pct: Option<u8>,
    pub reset_at: Option<String>,
}

/// Rolling rate-limit window utilization reported by a provider API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub label: String,
    pub used_pct: u8,
    pub remaining_pct: u8,
    pub reset_at: Option<String>,
}

/// Local SQLite run and token counts aggregated over a time window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LocalWindowStats {
    pub runs: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

/// Aggregated live quota, model catalog, and local token rollup for a single provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaStatus {
    pub provider: String,
    pub windows: Vec<QuotaWindow>,
    pub models: Vec<ModelQuotaInfo>,
    pub summary: Option<String>,
    pub local_5h: LocalWindowStats,
    pub local_7d: LocalWindowStats,
    pub error: Option<String>,
}

/// Point-in-time snapshot across Antigravity (Gemini), Claude OAuth, and OpenCode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub fetched_at_ms: i64,
    pub providers: Vec<ProviderQuotaStatus>,
}

impl QuotaSnapshot {
    /// Looks up a provider entry by name (case-insensitive).
    pub fn provider(&self, name: &str) -> Option<&ProviderQuotaStatus> {
        self.providers
            .iter()
            .find(|p| p.provider.eq_ignore_ascii_case(name))
    }
}

fn pct_from_fraction(frac: f64) -> u8 {
    let clamped = frac.clamp(0.0, 1.0);
    (clamped * 100.0).round() as u8
}

fn pct_from_utilization(util: f64) -> u8 {
    let clamped = util.clamp(0.0, 100.0);
    clamped.round() as u8
}

fn parse_model_version_key(id: &str) -> (u8, Reverse<u32>, Reverse<u32>, String) {
    let lower = id.to_ascii_lowercase();
    let is_gemini = lower.contains("gemini") || lower.contains("neon");
    let group = if is_gemini { 0 } else { 1 };

    let mut major = 0u32;
    let mut minor = 0u32;
    if let Some(idx) = lower.find("gemini-") {
        let after = &lower[idx + "gemini-".len()..];
        let digits: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = digits.split('.');
        if let Some(m) = parts.next().and_then(|s| s.parse::<u32>().ok()) {
            major = m;
        }
        if let Some(n) = parts.next().and_then(|s| s.parse::<u32>().ok()) {
            minor = n;
        }
    } else if lower.contains("neon") {
        // Treat standalone Neon codenames alongside newest Gemini tier.
        major = 4;
    }

    (group, Reverse(major), Reverse(minor), lower)
}

/// Parses `v1internal:fetchAvailableModels` responses (`availableModels` or `models`) without
/// filtering model IDs so Gemini 4 / Neon / 3.x / Claude-on-Antigravity models all appear.
pub fn parse_antigravity_models_payload(payload: &Value) -> Vec<ModelQuotaInfo> {
    let obj = payload
        .get("availableModels")
        .and_then(Value::as_object)
        .or_else(|| payload.get("models").and_then(Value::as_object));
    let Some(map) = obj else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(map.len());
    for (id, meta) in map {
        let trimmed_id = id.trim();
        if trimmed_id.is_empty() {
            continue;
        }
        let display_name = meta
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let quota_obj = meta.get("quotaInfo");
        // Proto3 JSON omits zero values: a `quotaInfo` without `remainingFraction`
        // means the quota is exhausted, not unknown.
        let remaining_pct = quota_obj.filter(|q| q.is_object()).map(|q| {
            pct_from_fraction(
                q.get("remainingFraction")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            )
        });
        let reset_at = quota_obj
            .and_then(|q| q.get("resetTime"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        out.push(ModelQuotaInfo {
            id: trimmed_id.to_owned(),
            display_name,
            remaining_pct,
            reset_at,
        });
    }

    out.sort_by_key(|a| parse_model_version_key(&a.id));
    out
}

/// Parses Anthropic `/api/oauth/usage` rolling 5-hour / 7-day utilization windows.
pub fn parse_claude_usage_payload(payload: &Value) -> (Vec<QuotaWindow>, Option<String>) {
    let mut windows = Vec::new();
    for (field, label) in [
        ("five_hour", "5h"),
        ("seven_day", "7d"),
        ("seven_day_sonnet", "7d_sonnet"),
        ("seven_day_opus", "7d_opus"),
    ] {
        let Some(obj) = payload.get(field).and_then(Value::as_object) else {
            continue;
        };
        let Some(util) = obj.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        let used_pct = pct_from_utilization(util);
        let remaining_pct = 100u8.saturating_sub(used_pct);
        let reset_at = obj
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        windows.push(QuotaWindow {
            label: label.to_owned(),
            used_pct,
            remaining_pct,
            reset_at,
        });
    }

    let extra_summary = payload
        .get("extra_usage")
        .and_then(Value::as_object)
        .filter(|obj| obj.get("is_enabled").and_then(Value::as_bool) == Some(true))
        .map(|obj| {
            let used = obj
                .get("used_credits")
                .and_then(Value::as_f64)
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "0".to_owned());
            let limit = obj
                .get("monthly_limit")
                .and_then(Value::as_f64)
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".to_owned());
            format!("extra_usage: {used}/{limit}")
        });

    (windows, extra_summary)
}

/// Parses the OpenCode Go usage meters: `rolling` (5 hours), `weekly` and `monthly`.
pub fn parse_opencode_go_usage(payload: &Value) -> Vec<QuotaWindow> {
    [("rolling", "5h"), ("weekly", "7d"), ("monthly", "month")]
        .into_iter()
        .filter_map(|(field, label)| {
            let meter = payload.get("usage")?.get(field)?;
            let used_pct = pct_from_utilization(meter.get("percent")?.as_f64()?);
            Some(QuotaWindow {
                label: label.to_owned(),
                used_pct,
                remaining_pct: 100 - used_pct,
                reset_at: meter
                    .get("resetsAt")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
        })
        .collect()
}

/// The OpenCode Go key the CLI saved at login; `None` when Go is not connected.
fn opencode_go_key(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(home.join(".local/share/opencode/auth.json")).ok()?;
    let auth: Value = serde_json::from_str(&raw).ok()?;
    let key = auth.get("opencode-go")?.get("key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

fn fetch_opencode_go_windows() -> Result<Vec<QuotaWindow>, String> {
    let Some(key) = user_home_dir().as_deref().and_then(opencode_go_key) else {
        return Ok(Vec::new());
    };
    let payload: Value = quota_http_agent(OPENCODE_GO_USAGE_URL)
        .get(OPENCODE_GO_USAGE_URL)
        .set("authorization", &format!("Bearer {key}"))
        .set("accept", "application/json")
        .call()
        .map_err(format_ureq_err)?
        .into_json()
        .map_err(|err| format!("invalid JSON: {err}"))?;
    Ok(parse_opencode_go_usage(&payload))
}

/// Parses the Unicode box output from `opencode stats --days 7` into a compact 1-line summary.
pub fn parse_opencode_stats_output(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let stripped = line
            .replace(['│', '┌', '┐', '└', '┘', '─', '├', '┤'], " ")
            .trim()
            .to_owned();
        if stripped.is_empty() {
            continue;
        }
        for (prefix, short) in [
            ("Sessions", "sessions"),
            ("Total Cost", "cost"),
            ("Input", "in"),
            ("Output", "out"),
            ("Cache Read", "cache"),
        ] {
            if let Some(rest) = stripped.strip_prefix(prefix) {
                let val = rest.trim();
                if !val.is_empty() {
                    parts.push(format!("{short}:{val}"));
                }
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

fn quota_http_agent(url: &str) -> ureq::Agent {
    antigravity_client::http_agent(url, 5, 6)
}

fn cli_discovery_options() -> RunCommandOptions {
    RunCommandOptions {
        wall_timeout: Some(CLI_DISCOVERY_WALL_TIMEOUT),
        ..RunCommandOptions::default()
    }
}

fn cli_discovery_command(name: &str) -> Command {
    let mut cmd = crate::cli_shims::probe_command(name);
    cmd.env_remove("DINGO_RUN_ID");
    cmd
}

fn format_ureq_err(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(status, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let snippet = body.split_whitespace().collect::<Vec<_>>().join(" ");
            if snippet.is_empty() {
                format!("HTTP {status}")
            } else {
                format!(
                    "HTTP {status}: {}",
                    snippet.chars().take(120).collect::<String>()
                )
            }
        }
        ureq::Error::Transport(t) => t.to_string(),
    }
}

fn fetch_antigravity_status(
    local_5h: LocalWindowStats,
    local_7d: LocalWindowStats,
) -> ProviderQuotaStatus {
    let token = match resolve_antigravity_token() {
        Ok(t) => t,
        Err(err) => {
            return ProviderQuotaStatus {
                provider: "antigravity".to_owned(),
                windows: Vec::new(),
                models: Vec::new(),
                summary: None,
                local_5h,
                local_7d,
                error: Some(err.to_string()),
            };
        }
    };

    let base_url = antigravity_client::resolve_base_url(None);
    let agent = quota_http_agent(&base_url);
    let project_id = antigravity_client::discover_project_id(&agent, &base_url, &token);

    match antigravity_client::fetch_available_models(
        &agent,
        &base_url,
        &token,
        project_id.as_deref(),
    ) {
        Ok(payload) => {
            let models = parse_antigravity_models_payload(&payload);
            let mut windows = Vec::new();
            if let Some((min_rem, reset_at)) = min_remaining_for(&models, |id| {
                let l = id.to_ascii_lowercase();
                l.contains("gemini") || l.contains("neon")
            }) {
                windows.push(QuotaWindow {
                    label: "gemini_min".to_owned(),
                    used_pct: 100u8.saturating_sub(min_rem),
                    remaining_pct: min_rem,
                    reset_at,
                });
            }
            if let Some((min_rem, reset_at)) =
                min_remaining_for(&models, |id| id.to_ascii_lowercase().contains("claude"))
            {
                windows.push(QuotaWindow {
                    label: "claude_pool".to_owned(),
                    used_pct: 100u8.saturating_sub(min_rem),
                    remaining_pct: min_rem,
                    reset_at,
                });
            }

            ProviderQuotaStatus {
                provider: "antigravity".to_owned(),
                windows,
                summary: (!models.is_empty())
                    .then(|| format!("{} model(s) available", models.len())),
                models,
                local_5h,
                local_7d,
                error: None,
            }
        }
        Err(err) => ProviderQuotaStatus {
            provider: "antigravity".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h,
            local_7d,
            error: Some(format_ureq_err(*err)),
        },
    }
}

fn min_remaining_for(
    models: &[ModelQuotaInfo],
    pred: impl Fn(&str) -> bool,
) -> Option<(u8, Option<String>)> {
    models
        .iter()
        .filter(|m| pred(&m.id))
        .filter_map(|m| m.remaining_pct.map(|rem| (rem, m.reset_at.clone())))
        .min_by_key(|(rem, _)| *rem)
}

fn fetch_claude_status(
    local_5h: LocalWindowStats,
    local_7d: LocalWindowStats,
) -> ProviderQuotaStatus {
    let tokens = match resolve_claude_tokens() {
        Ok(t) => t,
        Err(err) => {
            return ProviderQuotaStatus {
                provider: "claude".to_owned(),
                windows: Vec::new(),
                models: Vec::new(),
                summary: None,
                local_5h,
                local_7d,
                error: Some(err.to_string()),
            };
        }
    };

    let access_token = serde_json::to_value(&tokens).ok().and_then(|v| {
        v.get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    });
    let Some(access_token) = access_token else {
        return ProviderQuotaStatus {
            provider: "claude".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h,
            local_7d,
            error: Some("Claude OAuth access token missing".to_owned()),
        };
    };

    let agent = quota_http_agent(CLAUDE_USAGE_URL);
    match agent
        .get(CLAUDE_USAGE_URL)
        .set("authorization", &format!("Bearer {access_token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .set("user-agent", "claude-code/2.1.0")
        .set("accept", "application/json")
        .set("content-type", "application/json")
        .call()
    {
        Ok(resp) => match resp.into_json::<Value>() {
            Ok(payload) => {
                let (windows, summary) = parse_claude_usage_payload(&payload);
                ProviderQuotaStatus {
                    provider: "claude".to_owned(),
                    windows,
                    models: Vec::new(),
                    summary,
                    local_5h,
                    local_7d,
                    error: None,
                }
            }
            Err(err) => ProviderQuotaStatus {
                provider: "claude".to_owned(),
                windows: Vec::new(),
                models: Vec::new(),
                summary: None,
                local_5h,
                local_7d,
                error: Some(format!("invalid JSON: {err}")),
            },
        },
        Err(err) => ProviderQuotaStatus {
            provider: "claude".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h,
            local_7d,
            error: Some(format_ureq_err(err)),
        },
    }
}

/// Parses `agy models` output: one `<id>\t<display name>` row per model.
pub fn parse_agy_models_output(text: &str) -> Vec<ModelQuotaInfo> {
    text.lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let id = id.trim();
            if id.is_empty() || id.contains(' ') {
                return None;
            }
            Some(ModelQuotaInfo {
                id: id.to_owned(),
                display_name: Some(name.trim().to_owned()).filter(|n| !n.is_empty()),
                remaining_pct: None,
                reset_at: None,
            })
        })
        .collect()
}

fn fetch_agy_status(local_5h: LocalWindowStats, local_7d: LocalWindowStats) -> ProviderQuotaStatus {
    let mut cmd = cli_discovery_command("agy");
    cmd.arg("models");
    let opts = cli_discovery_options();
    let (models, error) = match run_command_capture(cmd, &opts, None) {
        Ok(out) if out.timed_out => (
            Vec::new(),
            Some(format!(
                "agy models timed out after {}s",
                CLI_DISCOVERY_WALL_TIMEOUT.as_secs()
            )),
        ),
        Ok(out) if out.success() => (parse_agy_models_output(&out.stdout), None),
        Ok(out) => (
            Vec::new(),
            Some(format!(
                "agy models exited with {}: {}",
                out.exit_code.unwrap_or(-1),
                out.stderr.trim()
            )),
        ),
        Err(err) => (Vec::new(), Some(format!("agy CLI unavailable: {err}"))),
    };
    ProviderQuotaStatus {
        provider: "agy".to_owned(),
        windows: Vec::new(),
        summary: (!models.is_empty()).then(|| format!("{} model(s) available", models.len())),
        models,
        local_5h,
        local_7d,
        error,
    }
}

fn fetch_opencode_status(
    local_5h: LocalWindowStats,
    local_7d: LocalWindowStats,
) -> ProviderQuotaStatus {
    let opts = cli_discovery_options();
    let mut models_cmd = cli_discovery_command("opencode");
    models_cmd.arg("models");
    let models_out = run_command_capture(models_cmd, &opts, None);

    let mut stats_cmd = cli_discovery_command("opencode");
    stats_cmd.args(["stats", "--days", "7"]);
    let stats_out = run_command_capture(stats_cmd, &opts, None);

    let mut error = None;
    let models: Vec<ModelQuotaInfo> = match models_out {
        Ok(out) if out.timed_out => {
            error = Some(format!(
                "opencode models timed out after {}s",
                CLI_DISCOVERY_WALL_TIMEOUT.as_secs()
            ));
            Vec::new()
        }
        Ok(out) if out.success() => out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.contains('/'))
            .take(80)
            .map(|id| ModelQuotaInfo {
                id: id.to_owned(),
                display_name: None,
                remaining_pct: None,
                reset_at: None,
            })
            .collect(),
        Ok(out) => {
            error = Some(format!(
                "opencode models exited with {}",
                out.exit_code.unwrap_or(-1)
            ));
            Vec::new()
        }
        Err(err) => {
            error = Some(format!("opencode CLI unavailable: {err}"));
            Vec::new()
        }
    };

    let summary = stats_out
        .ok()
        .filter(|o| o.success())
        .and_then(|o| parse_opencode_stats_output(&o.stdout));
    let windows = fetch_opencode_go_windows().unwrap_or_else(|err| {
        error.get_or_insert(err);
        Vec::new()
    });

    ProviderQuotaStatus {
        provider: "opencode".to_owned(),
        windows,
        models,
        summary,
        local_5h,
        local_7d,
        error,
    }
}

/// Returns `true` when `snapshot` indicates that `cli`'s provider quota is completely exhausted.
pub fn is_worker_exhausted(snapshot: &QuotaSnapshot, cli: CliKind) -> bool {
    match cli {
        CliKind::Claude | CliKind::ClaudeOauth => {
            let Some(p) = snapshot.provider("claude") else {
                return false;
            };
            p.windows.iter().any(|w| w.remaining_pct == 0)
        }
        CliKind::Antigravity | CliKind::Agy => {
            let status = if cli == CliKind::Agy {
                snapshot
                    .provider("agy")
                    .filter(|p| {
                        !p.windows.is_empty() || p.models.iter().any(|m| m.remaining_pct.is_some())
                    })
                    .or_else(|| snapshot.provider("antigravity"))
            } else {
                snapshot.provider("antigravity")
            };
            let Some(p) = status else {
                return false;
            };
            let gemini_models: Vec<u8> = p
                .models
                .iter()
                .filter(|m| {
                    let l = m.id.to_ascii_lowercase();
                    l.contains("gemini") || l.contains("neon")
                })
                .filter_map(|m| m.remaining_pct)
                .collect();
            if !gemini_models.is_empty() {
                return gemini_models.iter().all(|&rem| rem == 0);
            }
            let all_models: Vec<u8> = p.models.iter().filter_map(|m| m.remaining_pct).collect();
            if !all_models.is_empty() {
                return all_models.iter().all(|&rem| rem == 0);
            }
            !p.windows.is_empty() && p.windows.iter().all(|w| w.remaining_pct == 0)
        }
        CliKind::OpenCode => {
            let Some(p) = snapshot.provider("opencode") else {
                return false;
            };
            !p.windows.is_empty() && p.windows.iter().all(|w| w.remaining_pct == 0)
        }
        CliKind::OpenAi
        | CliKind::OpenRouter
        | CliKind::DeepSeek
        | CliKind::Ollama
        | CliKind::Anthropic
        | CliKind::Refuseless
        | CliKind::Codex => false,
    }
}

/// Returns the first worker in `candidates` that is not marked exhausted in `snapshot`.
pub fn select_available_worker(
    snapshot: &QuotaSnapshot,
    candidates: &[CliKind],
) -> Option<CliKind> {
    candidates
        .iter()
        .copied()
        .find(|&cli| !is_worker_exhausted(snapshot, cli))
}

pub fn local_snapshot(store: &SqliteStore) -> Result<QuotaSnapshot, crate::store::StoreError> {
    let now = now_ms();
    let five: HashMap<_, _> = store
        .local_usage(now - FIVE_HOURS_MS)?
        .into_iter()
        .collect();
    let providers = store
        .local_usage(now - SEVEN_DAYS_MS)?
        .into_iter()
        .map(|(provider, local_7d)| ProviderQuotaStatus {
            local_5h: five.get(&provider).cloned().unwrap_or_default(),
            provider,
            local_7d,
            summary: None,
            models: Vec::new(),
            windows: Vec::new(),
            error: None,
        })
        .collect();
    Ok(QuotaSnapshot {
        fetched_at_ms: now,
        providers,
    })
}

/// Fetch live windows where supported. Keep local totals even without a quota API.
pub fn collect_quota_snapshot(store: &SqliteStore) -> QuotaSnapshot {
    let now = now_ms();
    let local = local_snapshot(store).unwrap_or_else(|e| QuotaSnapshot {
        fetched_at_ms: now,
        providers: vec![ProviderQuotaStatus {
            provider: "Local usage".into(),
            error: Some(e.to_string()),
            local_5h: Default::default(),
            local_7d: Default::default(),
            windows: vec![],
            models: vec![],
            summary: None,
        }],
    });
    let local_5h_map: HashMap<_, _> = local
        .providers
        .iter()
        .map(|p| (p.provider.as_str(), p.local_5h.clone()))
        .collect();
    let local_7d_map: HashMap<_, _> = local
        .providers
        .iter()
        .map(|p| (p.provider.as_str(), p.local_7d.clone()))
        .collect();
    let ag_5h = local_5h_map.get("antigravity").cloned().unwrap_or_default();
    let ag_7d = local_7d_map.get("antigravity").cloned().unwrap_or_default();
    let cl_5h = local_5h_map.get("claude").cloned().unwrap_or_default();
    let cl_7d = local_7d_map.get("claude").cloned().unwrap_or_default();
    let oc_5h = local_5h_map.get("opencode").cloned().unwrap_or_default();
    let oc_7d = local_7d_map.get("opencode").cloned().unwrap_or_default();

    let ag_handle = thread::spawn(move || fetch_antigravity_status(ag_5h, ag_7d));
    let cl_handle = thread::spawn(move || fetch_claude_status(cl_5h, cl_7d));
    let oc_handle = thread::spawn(move || fetch_opencode_status(oc_5h, oc_7d));
    let agy_5h = local_5h_map.get("agy").cloned().unwrap_or_default();
    let agy_7d = local_7d_map.get("agy").cloned().unwrap_or_default();
    let agy_handle = thread::spawn(move || fetch_agy_status(agy_5h, agy_7d));

    let mut providers = vec![
        ag_handle.join().unwrap_or_else(|_| ProviderQuotaStatus {
            provider: "antigravity".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h: LocalWindowStats::default(),
            local_7d: LocalWindowStats::default(),
            error: Some("antigravity worker panicked".to_owned()),
        }),
        cl_handle.join().unwrap_or_else(|_| ProviderQuotaStatus {
            provider: "claude".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h: LocalWindowStats::default(),
            local_7d: LocalWindowStats::default(),
            error: Some("claude worker panicked".to_owned()),
        }),
        oc_handle.join().unwrap_or_else(|_| ProviderQuotaStatus {
            provider: "opencode".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h: LocalWindowStats::default(),
            local_7d: LocalWindowStats::default(),
            error: Some("opencode worker panicked".to_owned()),
        }),
        agy_handle.join().unwrap_or_else(|_| ProviderQuotaStatus {
            provider: "agy".to_owned(),
            windows: Vec::new(),
            models: Vec::new(),
            summary: None,
            local_5h: LocalWindowStats::default(),
            local_7d: LocalWindowStats::default(),
            error: Some("agy worker panicked".to_owned()),
        }),
    ];

    for entry in local.providers {
        if let Some(live) = providers.iter_mut().find(|p| p.provider == entry.provider) {
            live.local_5h = entry.local_5h;
            live.local_7d = entry.local_7d;
        } else {
            providers.push(entry);
        }
    }
    QuotaSnapshot {
        fetched_at_ms: now,
        providers,
    }
}

fn format_tokens_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", (tokens as f64) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", (tokens as f64) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn short_reset(reset_at: Option<&str>) -> String {
    match reset_at.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) if raw.len() >= 16 => format!(" reset {}", raw[..16].replace('T', " ")),
        Some(raw) => format!(" reset {raw}"),
        None => String::new(),
    }
}

/// Formats a compact header badge summarizing live 5h/7d Claude and Gemini remaining quota.
pub fn format_header_quota_badge(snapshot: &QuotaSnapshot) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(cl) = snapshot.provider("claude") {
        let mut cl_parts = Vec::new();
        for w in &cl.windows {
            if matches!(w.label.as_str(), "5h" | "7d") {
                cl_parts.push(format!("{}:{}%", w.label, w.used_pct));
            }
        }
        if !cl_parts.is_empty() {
            parts.push(format!("cl {}", cl_parts.join(" ")));
        }
    }
    if let Some(ag) = snapshot.provider("antigravity") {
        if let Some(w) = ag.windows.iter().find(|w| w.label == "gemini_min") {
            parts.push(format!("gem:{}%left", w.remaining_pct));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Formats human-readable multi-line quota & model availability status for CLI and TUI chat.
pub fn format_quota_lines(snapshot: &QuotaSnapshot) -> Vec<String> {
    let mut lines = Vec::new();
    for p in &snapshot.providers {
        let mut header = format!("[{}]", p.provider);
        if let Some(ref err) = p.error {
            header.push_str(&format!(" err: {err}"));
        } else if !p.windows.is_empty() {
            let win_str: Vec<String> = p
                .windows
                .iter()
                .map(|w| {
                    format!(
                        "{}: {}% used ({}% left{})",
                        w.label,
                        w.used_pct,
                        w.remaining_pct,
                        short_reset(w.reset_at.as_deref())
                    )
                })
                .collect();
            header.push(' ');
            header.push_str(&win_str.join(" | "));
        } else if let Some(ref s) = p.summary {
            header.push(' ');
            header.push_str(s);
        } else {
            header.push_str(" ok");
        }
        if p.windows.is_empty() {
            if let Some(ref s) = p.summary {
                if !header.contains(s) {
                    header.push_str(&format!(" ({s})"));
                }
            }
        } else if let Some(ref s) = p.summary {
            header.push_str(&format!(" | {s}"));
        }
        lines.push(header);

        if p.provider == "antigravity" && !p.models.is_empty() {
            let preview: Vec<String> = p
                .models
                .iter()
                .take(12)
                .map(|m| match m.remaining_pct {
                    Some(rem) => format!("{}:{}%", m.id, rem),
                    None => m.id.clone(),
                })
                .collect();
            let extra = p.models.len().saturating_sub(preview.len());
            let tail = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            lines.push(format!("  models: {}{tail}", preview.join(", ")));
        }

        if p.local_5h.runs > 0 || p.local_7d.runs > 0 {
            lines.push(format!(
                "  dingo local: 5h={} runs ({} in / {} out), 7d={} runs ({} in / {} out)",
                p.local_5h.runs,
                format_tokens_compact(p.local_5h.input_tokens),
                format_tokens_compact(p.local_5h.output_tokens),
                p.local_7d.runs,
                format_tokens_compact(p.local_7d.input_tokens),
                format_tokens_compact(p.local_7d.output_tokens),
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_agy_models_output() {
        let out = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-low\tClaude Opus 5.5 (Low)\n";
        let models = parse_agy_models_output(out);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-neon-high");
        assert_eq!(
            models[0].display_name.as_deref(),
            Some("Gemini 4 Neon (High)")
        );
    }

    #[test]
    fn antigravity_missing_remaining_fraction_means_exhausted() {
        let payload = json!({
            "models": {
                "gemini-3-flash": { "quotaInfo": { "resetTime": "2026-12-06T13:02:10Z" } },
                "claude-opus-5-5-low": { "quotaInfo": { "remainingFraction": 1 } },
                "tab_preview": {}
            }
        });
        let models = parse_antigravity_models_payload(&payload);
        let get = |id: &str| models.iter().find(|m| m.id == id).expect(id).remaining_pct;
        assert_eq!(get("gemini-3-flash"), Some(0));
        assert_eq!(get("claude-opus-5-5-low"), Some(100));
        assert_eq!(get("tab_preview"), None);
    }

    #[test]
    fn parses_antigravity_models_including_gemini4_and_quota() {
        let payload = json!({
            "models": {
                "gemini-3.8-flash-tiered": {
                    "displayName": "Gemini 3.8 Flash",
                    "quotaInfo": { "remainingFraction": 0.9, "resetTime": "2026-12-06T16:00:00Z" }
                },
                "gemini-4.0-neon-tiered": {
                    "displayName": "Gemini 4 Neon",
                    "quotaInfo": { "remainingFraction": 0.72, "resetTime": "2026-12-06T16:00:00Z" }
                },
                "claude-sonnet-5-5-high": {
                    "displayName": "Claude Sonnet 5.5",
                    "quotaInfo": { "remainingFraction": 0.5 }
                }
            }
        });
        let models = parse_antigravity_models_payload(&payload);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gemini-4.0-neon-tiered");
        assert_eq!(models[0].remaining_pct, Some(72));
        assert_eq!(models[1].id, "gemini-3.8-flash-tiered");
        assert_eq!(models[2].id, "claude-sonnet-5-5-high");
    }

    #[test]
    fn parses_claude_five_hour_and_seven_day_usage() {
        let payload = json!({
            "five_hour": { "utilization": 37.0, "resets_at": "2026-12-06T16:59:59+00:00" },
            "seven_day": { "utilization": 26.4, "resets_at": "2026-12-10T14:59:59+00:00" },
            "seven_day_sonnet": { "utilization": 1.0, "resets_at": "2026-12-11T20:00:00+00:00" },
            "seven_day_opus": null,
            "extra_usage": { "is_enabled": true, "used_credits": 4.5, "monthly_limit": 50.0 }
        });
        let (windows, extra) = parse_claude_usage_payload(&payload);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label, "5h");
        assert_eq!(windows[0].used_pct, 37);
        assert_eq!(windows[0].remaining_pct, 63);
        assert_eq!(windows[1].label, "7d");
        assert_eq!(windows[1].used_pct, 26);
        assert_eq!(extra.as_deref(), Some("extra_usage: 4.50/50.00"));
    }

    #[test]
    fn parses_opencode_go_meters_and_skips_missing_ones() {
        let windows = parse_opencode_go_usage(&json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z" },
                "weekly": { "status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z" }
            }
        }));
        let seen: Vec<_> = windows
            .iter()
            .map(|w| (w.label.as_str(), w.remaining_pct))
            .collect();
        assert_eq!(seen, [("5h", 70), ("7d", 0)]);
        assert_eq!(
            windows[0].reset_at.as_deref(),
            Some("2026-11-21T15:00:00.000Z")
        );
        assert!(parse_opencode_go_usage(&json!({ "error": {} })).is_empty());
    }

    #[test]
    fn opencode_go_key_is_read_only_from_its_own_entry() {
        let home = std::env::temp_dir().join(format!("dingo-go-key-{}", std::process::id()));
        let dir = home.join(".local/share/opencode");
        std::fs::create_dir_all(&dir).expect("create auth dir");
        assert_eq!(opencode_go_key(&home), None);
        let auth = dir.join("auth.json");
        std::fs::write(&auth, r#"{"other":{"type":"api","key":"no"}}"#).expect("write auth");
        assert_eq!(opencode_go_key(&home), None);
        std::fs::write(&auth, r#"{"opencode-go":{"type":"api","key":" go "}}"#)
            .expect("write auth");
        assert_eq!(opencode_go_key(&home).as_deref(), Some("go"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_opencode_stats_box_output() {
        let sample = "\
┌──────────────────────────┐
│         OVERVIEW         │
├──────────────────────────┤
│Sessions               25 │
└──────────────────────────┘
┌──────────────────────────┐
│       COST & TOKENS      │
├──────────────────────────┤
│Total Cost          $3.90 │
│Input                2.8M │
│Output             389.6K │
│Cache Read         112.0M │
└──────────────────────────┘";
        let summary = parse_opencode_stats_output(sample).expect("parse stats");
        assert_eq!(
            summary,
            "sessions:25 | cost:$3.90 | in:2.8M | out:389.6K | cache:112.0M"
        );
    }

    #[cfg(unix)]
    fn write_executable(path: &std::path::Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cli_discovery_command_skips_shim_dir() {
        // Re-exec in a child process so PATH and DINGO_RUN_ID changes stay isolated.
        if std::env::var_os("DINGO_TEST_QUOTA_SHIM_PATH").is_none() {
            let root = std::env::temp_dir().join(format!(
                "dingo-quota-shim-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let shims = root.join("shims");
            let real = root.join("real");
            std::fs::create_dir_all(&shims).unwrap();
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(shims.join(".dingo-shims"), "test shim dir\n").unwrap();
            write_executable(
                &shims.join("opencode"),
                "#!/bin/sh\necho blocked >&2\nexit 126\n",
            );
            write_executable(
                &real.join("opencode"),
                "#!/bin/sh\necho \"real-opencode ${DINGO_RUN_ID:-unset} $*\"\n",
            );
            let path = std::env::join_paths([shims.clone(), real.clone()]).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "quota::tests::cli_discovery_command_skips_shim_dir",
                    "--nocapture",
                ])
                .env("PATH", &path)
                .env("HOME", &root)
                .env("DINGO_RUN_ID", "run-shim-test")
                .env("DINGO_TEST_QUOTA_SHIM_PATH", &path)
                .env("DINGO_TEST_QUOTA_REAL_BIN", real.join("opencode"))
                .status()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "child test failed: {status:?}");
            return;
        }

        let real_bin =
            std::path::PathBuf::from(std::env::var_os("DINGO_TEST_QUOTA_REAL_BIN").unwrap());
        let mut cmd = cli_discovery_command("opencode");
        assert_eq!(cmd.get_program(), real_bin.as_os_str());
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "DINGO_RUN_ID" && value.is_none()));
        cmd.arg("models");
        let out = run_command_capture(cmd, &cli_discovery_options(), None).unwrap();
        assert!(out.success(), "stderr: {}", out.stderr);
        assert_eq!(out.stdout.trim(), "real-opencode unset models");
    }

    #[test]
    fn worker_exhaustion_helper_detects_exhausted_providers() {
        let snapshot = QuotaSnapshot {
            fetched_at_ms: 0,
            providers: vec![
                ProviderQuotaStatus {
                    provider: "claude".to_owned(),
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
                },
                ProviderQuotaStatus {
                    provider: "antigravity".to_owned(),
                    windows: vec![QuotaWindow {
                        label: "gemini_min".to_owned(),
                        used_pct: 100,
                        remaining_pct: 0,
                        reset_at: None,
                    }],
                    models: vec![
                        ModelQuotaInfo {
                            id: "gemini-3-flash".to_owned(),
                            display_name: None,
                            remaining_pct: Some(0),
                            reset_at: None,
                        },
                        ModelQuotaInfo {
                            id: "gemini-4-neon-high".to_owned(),
                            display_name: None,
                            remaining_pct: Some(65),
                            reset_at: None,
                        },
                    ],
                    summary: None,
                    local_5h: LocalWindowStats::default(),
                    local_7d: LocalWindowStats::default(),
                    error: None,
                },
            ],
        };

        assert!(is_worker_exhausted(&snapshot, CliKind::Claude));
        assert!(is_worker_exhausted(&snapshot, CliKind::ClaudeOauth));
        assert!(!is_worker_exhausted(&snapshot, CliKind::Antigravity));
        assert!(!is_worker_exhausted(&snapshot, CliKind::Agy));
        assert_eq!(
            select_available_worker(&snapshot, &[CliKind::ClaudeOauth, CliKind::Antigravity]),
            Some(CliKind::Antigravity)
        );
    }
}
