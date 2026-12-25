//! Shared Antigravity API client (project discovery, headers, endpoints, model mapping,
//! and timed HTTP agent).

use std::env;
use std::time::Duration;

use serde_json::{json, Value};

/// Primary Cloud Code (Antigravity) API endpoint.
pub const DEFAULT_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

/// Ordered Antigravity API endpoints (primary first, fallback second).
pub const ENDPOINTS: &[&str] = &[
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];

/// Default User-Agent header for Antigravity Cloud Code requests.
pub const USER_AGENT: &str = "antigravity";

/// Default `x-goog-api-client` header for Antigravity Cloud Code requests.
pub const GOOG_API_CLIENT: &str = "google-cloud-sdk vscode_cloudshelleditor/0.1";

/// Default HTTP connect timeout in seconds.
pub const DEFAULT_HTTP_CONNECT_SECS: u64 = 10;

/// Default HTTP read timeout in seconds.
pub const DEFAULT_HTTP_READ_SECS: u64 = 300;

/// Preferred Antigravity model candidates in descending priority order.
pub const PREFERRED_MODELS: &[&str] = &[
    "gemini-3.8-flash-tiered",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gemini-3-pro-high",
];

/// Fallback model ID if catalog discovery yields no known candidate.
pub const FALLBACK_MODEL: &str = "gemini-3.8-flash-tiered";

/// Builds a `ureq::Agent` for requests to `url` with explicit connect and read timeouts.
pub fn http_agent(url: &str, connect_secs: u64, read_secs: u64) -> ureq::Agent {
    let connect = Duration::from_secs(connect_secs.max(1));
    crate::http::agent_builder(url, connect, Duration::from_secs(read_secs.max(1))).build()
}

/// Builds the default timed HTTP agent (10s connect, 300s read).
pub fn default_http_agent(url: &str) -> ureq::Agent {
    http_agent(url, DEFAULT_HTTP_CONNECT_SECS, DEFAULT_HTTP_READ_SECS)
}

/// Resolves the Antigravity API base URL from an explicit override, `ANTIGRAVITY_BASE_URL`,
/// or [`DEFAULT_BASE_URL`].
pub fn resolve_base_url(override_url: Option<&str>) -> String {
    if let Some(url) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return url.trim_end_matches('/').to_owned();
    }
    if let Ok(env_url) = env::var("ANTIGRAVITY_BASE_URL") {
        let trimmed = env_url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    DEFAULT_BASE_URL.to_owned()
}

/// Returns the ordered candidate base URLs for a request (an explicit override disables fallback).
pub fn candidate_endpoints(override_url: Option<&str>) -> Vec<String> {
    if let Some(url) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return vec![url.trim_end_matches('/').to_owned()];
    }
    if let Ok(env_url) = env::var("ANTIGRAVITY_BASE_URL") {
        let trimmed = env_url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return vec![trimmed.to_owned()];
        }
    }
    ENDPOINTS.iter().map(|s| (*s).to_owned()).collect()
}

/// Normalizes a user- or config-supplied Antigravity model identifier.
pub fn normalize_model_id(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = trimmed
        .strip_prefix("antigravity/")
        .or_else(|| trimmed.strip_prefix("google/"))
        .unwrap_or(trimmed)
        .trim();
    match stripped.to_ascii_lowercase().as_str() {
        "gemini-flash" | "flash" => "gemini-3.8-flash-tiered".to_owned(),
        "gemini-pro" | "pro" => "gemini-3-pro-high".to_owned(),
        _ => stripped.to_owned(),
    }
}

/// Applies the shared Antigravity authorization and client identification headers.
pub fn apply_common_headers(request: ureq::Request, token: &str) -> ureq::Request {
    request
        .set("authorization", &format!("Bearer {token}"))
        .set("user-agent", USER_AGENT)
        .set("x-goog-api-client", GOOG_API_CLIENT)
        .set("content-type", "application/json")
}

/// The same headers for a request that is sent elsewhere.
pub(crate) fn common_headers(token: &str) -> Vec<(String, String)> {
    [
        ("authorization", format!("Bearer {token}").as_str()),
        ("user-agent", USER_AGENT),
        ("x-goog-api-client", GOOG_API_CLIENT),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec()
}

/// Calls `v1internal:loadCodeAssist` to discover the `cloudaicompanionProject` ID.
pub fn discover_project_id(agent: &ureq::Agent, base_url: &str, token: &str) -> Option<String> {
    let load_url = format!(
        "{}/v1internal:loadCodeAssist",
        base_url.trim_end_matches('/')
    );
    let resp = apply_common_headers(agent.post(&load_url), token)
        .send_json(json!({
            "metadata": {
                "ideType": "ANTIGRAVITY",
                "platform": "PLATFORM_UNSPECIFIED",
                "pluginType": "GEMINI"
            }
        }))
        .ok()?;
    let payload: Value = resp.into_json().ok()?;
    extract_project_id(&payload)
}

/// Extracts a trimmed, non-empty `cloudaicompanionProject` string from a `loadCodeAssist` payload.
pub fn extract_project_id(payload: &Value) -> Option<String> {
    payload
        .get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Calls `v1internal:fetchAvailableModels` and returns the raw JSON response.
pub fn fetch_available_models(
    agent: &ureq::Agent,
    base_url: &str,
    token: &str,
    project_id: Option<&str>,
) -> Result<Value, Box<ureq::Error>> {
    let fetch_url = format!(
        "{}/v1internal:fetchAvailableModels",
        base_url.trim_end_matches('/')
    );
    let req_body = match project_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(proj) => json!({ "project": proj }).to_string(),
        None => "{}".to_owned(),
    };
    let resp = apply_common_headers(agent.post(&fetch_url), token)
        .send_string(&req_body)
        .map_err(Box::new)?;
    resp.into_json().map_err(|e| Box::new(ureq::Error::from(e)))
}

/// Selects the best default model ID from a `fetchAvailableModels` payload.
pub fn select_default_model(payload: &Value) -> String {
    let available = payload.get("availableModels").and_then(Value::as_object);
    let models = payload.get("models").and_then(Value::as_object);

    for candidate in PREFERRED_MODELS {
        if available.is_some_and(|m| m.contains_key(*candidate))
            || models.is_some_and(|m| m.contains_key(*candidate))
        {
            return (*candidate).to_owned();
        }
    }
    if let Some(first) = available
        .and_then(|m| m.keys().next())
        .or_else(|| models.and_then(|m| m.keys().next()))
    {
        return first.to_owned();
    }
    FALLBACK_MODEL.to_owned()
}

/// Builds the `v1internal:generateContent` request body, including `"project"` when discovered.
pub fn build_generate_content_payload(
    model: &str,
    project_id: Option<&str>,
    system: &str,
    contents: &[Value],
    tool_schemas: Value,
) -> Value {
    build_generate_content_payload_with_thinking(
        model,
        project_id,
        system,
        contents,
        tool_schemas,
        None,
    )
}

/// Maps an effort string (`low|medium|high|xhigh|max`) to a Gemini `thinkingLevel`.
/// Gemini has no level above `high`, so `xhigh` and `max` collapse to it.
pub fn gemini_thinking_level(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" | "xhigh" | "max" => Some("high"),
        _ => None,
    }
}

/// Like [`build_generate_content_payload`], adding `generationConfig.thinkingConfig` when
/// `thinking_level` is set.
pub fn build_generate_content_payload_with_thinking(
    model: &str,
    project_id: Option<&str>,
    system: &str,
    contents: &[Value],
    tool_schemas: Value,
    thinking_level: Option<&str>,
) -> Value {
    let mut body = json!({
        "model": normalize_model_id(model),
        "request": {
            "contents": contents,
            "systemInstruction": {
                "role": "user",
                "parts": [{ "text": system }],
            },
            "tools": [{ "functionDeclarations": tool_schemas }],
        },
        "requestType": "agent",
        "userAgent": USER_AGENT,
    });
    if let Some(project) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("project".to_owned(), Value::String(project.to_owned()));
        }
    }
    if let Some(level) = thinking_level.map(str::trim).filter(|s| !s.is_empty()) {
        body["request"]["generationConfig"] = json!({
            "thinkingConfig": { "thinkingLevel": level, "includeThoughts": true },
        });
    }
    body
}

#[cfg(test)]
mod tests {

    #[test]
    fn thinking_level_maps_effort_and_caps_at_high() {
        assert_eq!(gemini_thinking_level("low"), Some("low"));
        assert_eq!(gemini_thinking_level(" Medium "), Some("medium"));
        assert_eq!(gemini_thinking_level("high"), Some("high"));
        assert_eq!(gemini_thinking_level("xhigh"), Some("high"));
        assert_eq!(gemini_thinking_level("max"), Some("high"));
        assert_eq!(gemini_thinking_level("bogus"), None);
    }

    #[test]
    fn payload_adds_thinking_config_only_when_requested() {
        let plain =
            build_generate_content_payload("gemini-3-pro-high", None, "sys", &[], json!([]));
        assert!(plain["request"].get("generationConfig").is_none());

        let tuned = build_generate_content_payload_with_thinking(
            "gemini-3-pro-high",
            None,
            "sys",
            &[],
            json!([]),
            Some("low"),
        );
        assert_eq!(
            tuned["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        let blank = build_generate_content_payload_with_thinking(
            "gemini-3-pro-high",
            None,
            "sys",
            &[],
            json!([]),
            Some("  "),
        );
        assert!(blank["request"].get("generationConfig").is_none());
    }
    use super::*;

    #[test]
    fn generate_content_payload_includes_discovered_project() {
        let contents = vec![json!({
            "role": "user",
            "parts": [{ "text": "hello" }]
        })];
        let payload = build_generate_content_payload(
            "google/gemini-3.8-flash-tiered",
            Some("my-gcp-project-123"),
            "system prompt",
            &contents,
            json!([]),
        );
        assert_eq!(payload["project"], "my-gcp-project-123");
        assert_eq!(payload["model"], "gemini-3.8-flash-tiered");
        assert_eq!(payload["requestType"], "agent");
        assert_eq!(payload["userAgent"], USER_AGENT);
        assert_eq!(
            payload["request"]["systemInstruction"]["parts"][0]["text"],
            "system prompt"
        );
    }

    #[test]
    fn generate_content_payload_omits_blank_project() {
        let payload =
            build_generate_content_payload("gemini-3-pro-high", Some("   "), "sys", &[], json!([]));
        assert!(payload.get("project").is_none());
        assert_eq!(payload["model"], "gemini-3-pro-high");
    }

    #[test]
    fn normalizes_model_ids_and_selects_default() {
        assert_eq!(
            normalize_model_id("antigravity/gemini-4-neon-high"),
            "gemini-4-neon-high"
        );
        assert_eq!(
            normalize_model_id("google/gemini-3-pro-high"),
            "gemini-3-pro-high"
        );
        assert_eq!(normalize_model_id("flash"), "gemini-3.8-flash-tiered");
        assert_eq!(normalize_model_id("pro"), "gemini-3-pro-high");

        let catalog = json!({
            "models": {
                "other-model": {},
                "gemini-3.1-flash-lite": {}
            }
        });
        assert_eq!(select_default_model(&catalog), "gemini-3.1-flash-lite");
    }

    #[test]
    fn extracts_project_id_from_load_code_assist_response() {
        assert_eq!(
            extract_project_id(&json!({"cloudaicompanionProject": " proj-abc "})),
            Some("proj-abc".to_owned())
        );
        assert_eq!(
            extract_project_id(&json!({"cloudaicompanionProject": "   "})),
            None
        );
        assert_eq!(extract_project_id(&json!({})), None);
    }

    #[test]
    fn default_http_agent_constructs_cleanly() {
        let _agent = default_http_agent(DEFAULT_BASE_URL);
        let _short = http_agent(DEFAULT_BASE_URL, 5, 6);
    }
}
