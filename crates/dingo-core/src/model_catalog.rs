//! What Dingo knows about each backend's models: names, context windows, prices and efforts.
//!
//! Claude starts from a built-in lineup and is refreshed from the Models API. Codex and
//! OpenCode publish their catalogs in local cache files, which are parsed once per change.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::Value;

use crate::adapter::ProviderId;
use crate::config::{load_cached_model_limits, models_dev_info_with_home, user_home_dir};
use crate::cost::{
    ModelPricing, PRICING_CLAUDE_FABLE, PRICING_CLAUDE_HAIKU, PRICING_CLAUDE_OPUS,
    PRICING_CLAUDE_SONNET,
};
use crate::providers::Facts;

/// Known facts about one model. Prices are USD per million tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ModelInfo {
    pub name: Option<String>,
    pub context: Option<u64>,
    pub input: Option<f64>,
    pub output: Option<f64>,
    #[serde(skip)]
    pub cache_read: Option<f64>,
    #[serde(skip)]
    pub cache_write: Option<f64>,
    pub default_effort: Option<String>,
    pub efforts: Option<Vec<String>>,
}

impl ModelInfo {
    /// The complete price, or `None` when input or output is unknown. Cached tokens cost as much
    /// as fresh input when the vendor lists no separate rate.
    pub fn pricing(&self) -> Option<ModelPricing> {
        let input = self.input?;
        Some(ModelPricing {
            input_per_mtok: input,
            output_per_mtok: self.output?,
            cache_read_per_mtok: self.cache_read.unwrap_or(input),
            cache_write_per_mtok: self.cache_write.unwrap_or(input),
        })
    }
}

/// `(id, name, price, default effort)`, in the order the picker shows them.
const CLAUDE_LINEUP: [(&str, &str, ModelPricing, &str); 6] = [
    (
        "claude-opus-5-6",
        "Claude Opus 5.6",
        PRICING_CLAUDE_OPUS,
        "medium",
    ),
    (
        "claude-sonnet-5-6",
        "Claude Sonnet 5.6",
        PRICING_CLAUDE_SONNET,
        "medium",
    ),
    (
        "claude-fable-5-2",
        "Claude Fable 5.2",
        PRICING_CLAUDE_FABLE,
        "high",
    ),
    (
        "claude-haiku-5-5",
        "Claude Haiku 5.5",
        PRICING_CLAUDE_HAIKU,
        "medium",
    ),
    (
        "claude-opus-5-5",
        "Claude Opus 5.5",
        PRICING_CLAUDE_OPUS,
        "medium",
    ),
    (
        "claude-sonnet-5-5",
        "Claude Sonnet 5.5",
        PRICING_CLAUDE_SONNET,
        "high",
    ),
];
const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CLAUDE_CONTEXT: u64 = 1_000_000;
const CLAUDE_REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// One row of `GET /v1/models`.
#[derive(Debug, Clone, PartialEq)]
struct ApiModel {
    id: String,
    name: Option<String>,
    context: Option<u64>,
}

#[derive(Debug)]
struct ApiModels {
    models: Vec<ApiModel>,
    fetched_at: Option<Instant>,
    refreshing: bool,
}

static CLAUDE_API_MODELS: Mutex<ApiModels> = Mutex::new(ApiModels {
    models: Vec::new(),
    fetched_at: None,
    refreshing: false,
});

/// Claude model ids for the picker: the built-in lineup, narrowed and extended by what the
/// account can use once [`refresh_claude_models`] has run.
pub fn claude_model_ids() -> Vec<String> {
    CLAUDE_API_MODELS.lock().map_or_else(
        |_| merge_claude_ids(&[]),
        |cache| merge_claude_ids(&cache.models),
    )
}

fn merge_claude_ids(api: &[ApiModel]) -> Vec<String> {
    let lineup = CLAUDE_LINEUP.iter().map(|(id, ..)| *id);
    if api.is_empty() {
        return lineup.map(str::to_owned).collect();
    }
    let served = |id: &str| api.iter().any(|m| m.id == id);
    let extra = api
        .iter()
        .map(|m| m.id.as_str())
        .filter(|id| CLAUDE_LINEUP.iter().all(|(known, ..)| known != id));
    lineup
        .filter(|id| served(id))
        .chain(extra)
        .map(str::to_owned)
        .collect()
}

/// Reloads the Claude list from the Models API when it is older than six hours. Blocks for
/// the request, so call it off the response path. Returns `true` when new data arrived.
pub fn refresh_claude_models() -> bool {
    {
        let Ok(mut cache) = CLAUDE_API_MODELS.lock() else {
            return false;
        };
        let fresh = cache
            .fetched_at
            .is_some_and(|at| at.elapsed() < CLAUDE_REFRESH_INTERVAL);
        if fresh || cache.refreshing {
            return false;
        }
        cache.refreshing = true;
    }
    let models = crate::credentials::fetch_claude_models()
        .map(|payload| parse_api_models(&payload))
        .unwrap_or_default();
    let Ok(mut cache) = CLAUDE_API_MODELS.lock() else {
        return false;
    };
    cache.refreshing = false;
    if models.is_empty() {
        return false;
    }
    cache.models = models;
    cache.fetched_at = Some(Instant::now());
    true
}

fn parse_api_models(payload: &Value) -> Vec<ApiModel> {
    payload["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some(ApiModel {
                id: m["id"].as_str()?.to_owned(),
                name: m["display_name"].as_str().map(str::to_owned),
                context: m["max_input_tokens"].as_u64(),
            })
        })
        .collect()
}

/// Everything known about `model` on `backend`, or `None` when nothing is.
pub fn model_info(backend: ProviderId, model: &str) -> Option<ModelInfo> {
    model_info_with_home(user_home_dir().as_deref(), backend, model)
}

/// [`model_info`] reading the catalog files under `home`.
pub(crate) fn model_info_with_home(
    home: Option<&Path>,
    backend: ProviderId,
    model: &str,
) -> Option<ModelInfo> {
    let model = model.trim();
    let provider = backend.provider();
    let known = match provider.facts {
        Facts::Claude => {
            let api = CLAUDE_API_MODELS
                .lock()
                .ok()
                .and_then(|cache| cache.models.iter().find(|m| m.id == model).cloned());
            claude_info(home, model, api)
        }
        Facts::Codex => home.and_then(|home| codex_info(home, model)),
        Facts::ModelsDev("") => home.and_then(|home| models_dev_info_with_home(home, model)),
        Facts::ModelsDev(vendor) => {
            home.and_then(|home| models_dev_info_with_home(home, &format!("{vendor}/{model}")))
        }
        // These serve other vendors' models under their own ids, so the window is the one that
        // auto-compaction already derives from the closest name.
        Facts::Google => home.and_then(|home| antigravity_info(home, model)),
        Facts::ClosestName => home
            .and_then(|home| load_cached_model_limits(home, model))
            .map(|context| ModelInfo {
                context: Some(context),
                ..ModelInfo::default()
            }),
        Facts::Nowhere => None,
    };
    // What the user wrote down counts for more than a guess.
    match provider.context {
        Some(context) => Some(ModelInfo {
            context: Some(context),
            ..known.unwrap_or_default()
        }),
        None => known,
    }
}

/// An Antigravity id is a Gemini id plus an effort level, so Google's entry has its price.
fn antigravity_info(home: &Path, model: &str) -> Option<ModelInfo> {
    let base = match model.rsplit_once('-') {
        Some((base, effort)) if CLAUDE_EFFORTS.contains(&effort) => base,
        _ => model,
    };
    let google = models_dev_info_with_home(home, &format!("google/{base}"));
    let context = load_cached_model_limits(home, model);
    if google.is_none() && context.is_none() {
        return None;
    }
    Some(ModelInfo {
        name: None,
        context,
        efforts: None,
        ..google.unwrap_or_default()
    })
}

fn claude_info(home: Option<&Path>, model: &str, api: Option<ApiModel>) -> Option<ModelInfo> {
    let (id, long_context) = match model.strip_suffix("[1m]") {
        Some(id) => (id, true),
        None => (model, false),
    };
    let lineup = CLAUDE_LINEUP.iter().find(|(known, ..)| {
        let family = known.split('-').nth(1);
        // Full id, dated snapshot of it, or a Claude Code alias such as `opus`.
        id == *known
            || id
                .strip_prefix(known)
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
            || family == Some(id)
    });
    let mut info = match lineup {
        Some((_, name, price, effort)) => Some(ModelInfo {
            name: Some((*name).to_owned()),
            context: Some(CLAUDE_CONTEXT),
            input: Some(price.input_per_mtok),
            output: Some(price.output_per_mtok),
            cache_read: Some(price.cache_read_per_mtok),
            cache_write: Some(price.cache_write_per_mtok),
            default_effort: Some((*effort).to_owned()),
            efforts: Some(CLAUDE_EFFORTS.map(str::to_owned).to_vec()),
        }),
        None => home.and_then(|home| models_dev_info_with_home(home, &format!("anthropic/{id}"))),
    };
    if let Some(api) = api {
        let known = info.get_or_insert_with(ModelInfo::default);
        known.name = api.name.or(known.name.take());
        known.context = api.context.or(known.context);
    }
    if long_context {
        info.get_or_insert_with(ModelInfo::default).context = Some(CLAUDE_CONTEXT);
    }
    info
}

struct CodexModel {
    slug: String,
    hidden: bool,
    info: ModelInfo,
}

struct CodexCache {
    path: PathBuf,
    mtime: Option<SystemTime>,
    models: Vec<CodexModel>,
}

static CODEX_MODELS: Mutex<Option<CodexCache>> = Mutex::new(None);

/// Models the installed Codex CLI offers, or `None` before Codex has cached its list.
pub fn codex_model_ids() -> Option<Vec<String>> {
    with_codex_models(&user_home_dir()?, |models| {
        models
            .iter()
            .filter(|m| !m.hidden)
            .map(|m| m.slug.clone())
            .collect::<Vec<_>>()
    })
    .filter(|ids| !ids.is_empty())
}

fn codex_info(home: &Path, model: &str) -> Option<ModelInfo> {
    let priced = models_dev_info_with_home(home, &format!("openai/{model}"));
    let local = with_codex_models(home, |models| {
        models
            .iter()
            .find(|m| m.slug == model)
            .map(|m| m.info.clone())
    })
    .flatten();
    // Codex runs a smaller window than the API offers, so its own number wins.
    match (local, priced) {
        (Some(local), Some(priced)) => Some(ModelInfo {
            input: priced.input,
            output: priced.output,
            cache_read: priced.cache_read,
            cache_write: priced.cache_write,
            ..local
        }),
        (local, priced) => local.or(priced),
    }
}

fn with_codex_models<T>(home: &Path, read: impl FnOnce(&[CodexModel]) -> T) -> Option<T> {
    let path = home.join(".codex").join("models_cache.json");
    let mtime = fs::metadata(&path).ok()?.modified().ok();
    let mut cache = CODEX_MODELS.lock().ok()?;
    if !cache
        .as_ref()
        .is_some_and(|c| c.path == path && c.mtime == mtime)
    {
        let models = parse_codex_models(&fs::read_to_string(&path).ok()?);
        *cache = Some(CodexCache {
            path,
            mtime,
            models,
        });
    }
    cache.as_ref().map(|c| read(&c.models))
}

fn parse_codex_models(raw: &str) -> Vec<CodexModel> {
    let root: Value = serde_json::from_str(raw).unwrap_or_default();
    let text = |v: &Value| v.as_str().map(str::to_owned);
    root["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some(CodexModel {
                slug: text(&m["slug"])?,
                hidden: m["visibility"] == "hide",
                info: ModelInfo {
                    name: text(&m["display_name"]),
                    context: m["context_window"].as_u64(),
                    default_effort: text(&m["default_reasoning_level"]),
                    efforts: m["supported_reasoning_levels"]
                        .as_array()
                        .map(|levels| levels.iter().filter_map(|l| text(&l["effort"])).collect()),
                    ..ModelInfo::default()
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(id: &str, name: &str, context: u64) -> ApiModel {
        ApiModel {
            id: id.to_owned(),
            name: Some(name.to_owned()),
            context: Some(context),
        }
    }

    #[test]
    fn claude_ids_follow_the_lineup_until_the_api_answers() {
        assert_eq!(
            merge_claude_ids(&[]),
            [
                "claude-opus-5-6",
                "claude-sonnet-5-6",
                "claude-fable-5-2",
                "claude-haiku-5-5",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
            ]
        );
        let served = [
            api("claude-next-6", "Claude Next 6", 2_000_000),
            api("claude-haiku-5-5", "Claude Haiku 5.5", 1_000_000),
            api("claude-opus-5-6", "Claude Opus 5.6", 1_000_000),
        ];
        assert_eq!(
            merge_claude_ids(&served),
            ["claude-opus-5-6", "claude-haiku-5-5", "claude-next-6"]
        );
    }

    #[test]
    fn claude_info_resolves_ids_snapshots_aliases_and_long_context() {
        let opus = claude_info(None, "claude-opus-5-6", None).expect("lineup model");
        assert_eq!(opus.name.as_deref(), Some("Claude Opus 5.6"));
        assert_eq!(
            (opus.context, opus.input, opus.output),
            (Some(1_000_000), Some(4.0), Some(20.0))
        );
        assert_eq!(opus.default_effort.as_deref(), Some("medium"));
        for alias in ["opus", "opus[1m]", "claude-opus-5-6-20261130"] {
            assert_eq!(
                claude_info(None, alias, None).as_ref(),
                Some(&opus),
                "{alias}"
            );
        }
        let long = claude_info(None, "claude-unlisted-1[1m]", None).expect("explicit window");
        assert_eq!((long.context, long.input), (Some(1_000_000), None));
        assert_eq!(claude_info(None, "claude-unlisted-1", None), None);

        let refreshed = claude_info(
            None,
            "claude-opus-5-6",
            Some(api("claude-opus-5-6", "Opus, renamed", 900_000)),
        )
        .expect("refreshed");
        assert_eq!(refreshed.name.as_deref(), Some("Opus, renamed"));
        assert_eq!(
            (refreshed.context, refreshed.input),
            (Some(900_000), Some(4.0))
        );
    }

    #[test]
    fn models_api_rows_without_an_id_are_skipped() {
        let payload = serde_json::json!({"data": [
            {"type": "model", "id": "claude-opus-5-6", "display_name": "Claude Opus 5.6", "max_input_tokens": 1_000_000},
            {"display_name": "broken"},
        ]});
        assert_eq!(
            parse_api_models(&payload),
            [api("claude-opus-5-6", "Claude Opus 5.6", 1_000_000)]
        );
        assert!(parse_api_models(&serde_json::json!({"type": "error"})).is_empty());
    }

    #[test]
    fn codex_cache_is_read_once_per_change() {
        let home = std::env::temp_dir().join(format!("dingo-codex-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(home.join(".codex")).unwrap();
        let file = home.join(".codex/models_cache.json");
        fs::write(
            &file,
            r#"{"models":[
                {"slug":"gpt-a","display_name":"GPT A","context_window":272000,"visibility":"list",
                 "default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"gpt-b","visibility":"hide"}]}"#,
        )
        .unwrap();
        let read = |models: &[CodexModel]| {
            models
                .iter()
                .map(|m| (m.slug.clone(), m.hidden, m.info.clone()))
                .collect::<Vec<_>>()
        };
        let models = with_codex_models(&home, read).expect("cache file");
        assert_eq!(
            models[0].2,
            ModelInfo {
                name: Some("GPT A".into()),
                context: Some(272_000),
                default_effort: Some("low".into()),
                efforts: Some(vec!["low".into(), "high".into()]),
                ..ModelInfo::default()
            }
        );
        assert_eq!((models[0].1, models[1].1), (false, true));

        fs::write(&file, r#"{"models":[{"slug":"gpt-c"}]}"#).unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(with_codex_models(&home, read).unwrap()[0].0, "gpt-c");
        fs::remove_dir_all(&home).unwrap();
        assert!(with_codex_models(&home, read).is_none());
    }
}
