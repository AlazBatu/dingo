//! OpenAI-compatible Chat Completions adapter driving Dingo's native tool harness.
//!
//! Powers `openai`, `openrouter`, `deepseek`, `refuseless`, and local `ollama` backends from a
//! single HTTP + tool-loop implementation with preset base URLs, API key env vars, and defaults.

use std::env;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, CliKind};
use crate::antigravity_client::{DEFAULT_HTTP_CONNECT_SECS, DEFAULT_HTTP_READ_SECS};
use crate::config::EffortLevel;
use crate::providers::MAX_TOOL_OUTPUT_BYTES;
use crate::tools::{anthropic_tool_schemas, execute_tool};

const HARNESS_SYSTEM_PROMPT: &str =
    "You are a focused coding agent working in a project directory. \
Use the provided tools (read, write, edit, bash, grep) to inspect and change files. \
Make minimal changes that satisfy the request, then verify them (tests/build) before finishing. \
When you are done, reply with a short plain-text summary.";

const TOOL_TURN_GRACE: usize = 8;
const FALLBACK_TOOL_TURNS: usize = 88;
const UNLIMITED_BUDGET_TOOL_TURNS: usize = 1000;

fn max_tool_turns() -> usize {
    match crate::tools::current_run_context().map(|ctx| ctx.max_tool_calls) {
        Some(0) => UNLIMITED_BUDGET_TOOL_TURNS,
        Some(calls) => (calls as usize).saturating_add(TOOL_TURN_GRACE),
        None => FALLBACK_TOOL_TURNS,
    }
}

/// Converts Dingo's canonical tool schemas into OpenAI Chat Completions `tools` definitions.
pub fn openai_tool_schemas() -> Vec<Value> {
    anthropic_tool_schemas()
        .into_iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?;
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parameters = tool
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": description,
                    "parameters": parameters,
                }
            }))
        })
        .collect()
}

/// Preset metadata for an OpenAI-compatible provider backend.
#[derive(Debug, Clone, Copy)]
struct ProviderPreset {
    base_url: &'static str,
    base_url_env: &'static str,
    api_key_env: Option<&'static str>,
    default_model: &'static str,
    supports_reasoning_effort: bool,
}

fn preset_for(kind: CliKind) -> ProviderPreset {
    match kind {
        CliKind::OpenRouter => ProviderPreset {
            base_url: "https://openrouter.ai/api/v1",
            base_url_env: "OPENROUTER_BASE_URL",
            api_key_env: Some("OPENROUTER_API_KEY"),
            default_model: "anthropic/claude-sonnet-4.5",
            supports_reasoning_effort: true,
        },
        CliKind::DeepSeek => ProviderPreset {
            base_url: "https://api.deepseek.com/v1",
            base_url_env: "DEEPSEEK_BASE_URL",
            api_key_env: Some("DEEPSEEK_API_KEY"),
            default_model: "deepseek-chat",
            supports_reasoning_effort: false,
        },
        CliKind::Ollama => ProviderPreset {
            base_url: "http://127.0.0.1:11434/v1",
            base_url_env: "OLLAMA_HOST",
            api_key_env: None,
            // Which models exist depends on the computer, see `installed_ollama_models`.
            default_model: "",
            supports_reasoning_effort: false,
        },
        CliKind::Refuseless => ProviderPreset {
            base_url: "https://api.refuseless.com/v1",
            base_url_env: "REFUSELESS_BASE_URL",
            api_key_env: Some("REFUSELESS_API_KEY"),
            default_model: "deepseek-v4.1-flash-abliterated-fast",
            supports_reasoning_effort: false,
        },
        _ => ProviderPreset {
            base_url: "https://api.openai.com/v1",
            base_url_env: "OPENAI_BASE_URL",
            api_key_env: Some("OPENAI_API_KEY"),
            default_model: "gpt-5.4",
            supports_reasoning_effort: true,
        },
    }
}

/// Model that Dingo names when it asks the user to install one.
pub const OLLAMA_PULL_COMMAND: &str = "ollama pull qwen2.5-coder";

/// What a run uses that names no model. Dingo always used the first name before it asked the
/// server, so bots and routines that count on it keep it. Otherwise the newest one.
fn pick_ollama_model(models: Vec<String>) -> Option<String> {
    const BEFORE: &str = "qwen2.5-coder:14b";
    match models.iter().any(|name| name == BEFORE) {
        true => Some(BEFORE.to_owned()),
        false => models.into_iter().next(),
    }
}

/// Models installed in the Ollama server at `base_url`, newest first. `None` when no server answers.
fn ollama_models_at(base_url: &str, connect: std::time::Duration) -> Option<Vec<String>> {
    let root = base_url.strip_suffix("/v1").unwrap_or(base_url);
    let list: Value = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(connect)
        .timeout_read(std::time::Duration::from_secs(2))
        .build()
        .get(&format!("{root}/api/tags"))
        .call()
        .ok()?
        .into_json()
        .ok()?;
    let models = list["models"].as_array()?;
    Some(
        models
            .iter()
            .filter_map(|model| {
                let name = model["name"].as_str().filter(|name| !name.is_empty())?;
                let family = model["details"]["family"].as_str().unwrap_or("");
                // An embedding model cannot answer a message.
                (!name.contains("embed") && !family.contains("bert")).then(|| name.to_owned())
            })
            .collect(),
    )
}

/// Models installed in the local Ollama server. `None` when it does not run.
pub fn installed_ollama_models() -> Option<Vec<String>> {
    // Short, because a screen waits for the answer.
    ollama_models_at(
        &OpenAiCompatAdapter::for_kind(CliKind::Ollama, None).resolve_base_url(),
        std::time::Duration::from_millis(200),
    )
}

/// Native tool-calling adapter for OpenAI-compatible Chat Completions endpoints.
#[derive(Debug, Clone)]
pub struct OpenAiCompatAdapter {
    kind: CliKind,
    model: String,
    effort: Option<EffortLevel>,
    base_url_override: Option<String>,
    api_key_override: Option<String>,
    http_connect_secs: u64,
    http_read_secs: u64,
}

impl OpenAiCompatAdapter {
    pub fn for_kind(kind: CliKind, model: Option<&str>) -> Self {
        let preset = preset_for(kind);
        let resolved_model = model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| preset.default_model.to_owned());
        Self {
            kind,
            model: resolved_model,
            effort: None,
            base_url_override: None,
            api_key_override: None,
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
        }
    }

    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_timeouts(mut self, connect_secs: u64, read_secs: u64) -> Self {
        self.http_connect_secs = connect_secs.max(1);
        self.http_read_secs = read_secs.max(1);
        self
    }

    pub fn with_test_setup(
        kind: CliKind,
        base_url: String,
        api_key: Option<String>,
        model: String,
    ) -> Self {
        Self {
            kind,
            model,
            effort: None,
            base_url_override: Some(base_url),
            api_key_override: api_key,
            http_connect_secs: DEFAULT_HTTP_CONNECT_SECS,
            http_read_secs: DEFAULT_HTTP_READ_SECS,
        }
    }

    fn resolve_base_url(&self) -> String {
        if let Some(ref custom) = self.base_url_override {
            return custom.trim_end_matches('/').to_owned();
        }
        let preset = preset_for(self.kind);
        if let Ok(raw) = env::var(preset.base_url_env) {
            let trimmed = raw.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                if self.kind == CliKind::Ollama && !trimmed.ends_with("/v1") {
                    let with_scheme =
                        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                            trimmed.to_owned()
                        } else {
                            format!("http://{trimmed}")
                        };
                    return format!("{with_scheme}/v1");
                }
                return trimmed.to_owned();
            }
        }
        preset.base_url.to_owned()
    }

    /// The first installed Ollama model, for a run that names none.
    fn first_ollama_model(&self) -> Result<String, AdapterError> {
        let connect = std::time::Duration::from_secs(self.http_connect_secs);
        let models = ollama_models_at(&self.resolve_base_url(), connect).ok_or_else(|| {
            AdapterError::Transient(
                "ollama does not answer; start it with `ollama serve`".to_owned(),
            )
        })?;
        pick_ollama_model(models).ok_or_else(|| AdapterError::ProcessFailed {
            binary: self.kind.binary_name().to_owned(),
            exit_code: None,
            stderr: format!("no model is installed; run `{OLLAMA_PULL_COMMAND}`"),
        })
    }

    fn resolve_api_key(&self) -> Result<Option<String>, AdapterError> {
        if let Some(ref key) = self.api_key_override {
            return Ok(Some(key.clone()));
        }
        let preset = preset_for(self.kind);
        let Some(env_name) = preset.api_key_env else {
            return Ok(None);
        };
        let key = env::var(env_name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| crate::providers::read_provider_api_key(self.kind.binary_name()))
            .ok_or_else(|| AdapterError::ProcessFailed {
                binary: self.kind.binary_name().to_owned(),
                exit_code: None,
                stderr: format!(
                    "missing API key: set {env_name} or run /key {} <api-key>",
                    self.kind.binary_name()
                ),
            })?;
        Ok(Some(key))
    }

    fn call_api(&self, messages: &[Value], tools: &[Value]) -> Result<Value, AdapterError> {
        let custom = self.kind == CliKind::OpenAi && self.model.starts_with('@');
        let (api_key, base, model) = if custom {
            let fail = |message: String| AdapterError::ProcessFailed {
                binary: "openai".into(),
                exit_code: None,
                stderr: message,
            };
            let data = match crate::tools::current_run_context() {
                Some(ctx) => ctx.data_dir,
                None => crate::config::resolve_data_dir().map_err(|e| fail(e.to_string()))?,
            };
            let ep = crate::store::SqliteStore::open(&data.join("state.db"))
                .and_then(|db| db.endpoint_for(&self.model))
                .map_err(|e| fail(e.to_string()))?;
            ep.validate().map_err(|e| fail(e.to_string()))?;
            let key = ep.key();
            if key.is_none() && ep.base_url.starts_with("https://") {
                return Err(fail(format!("missing profile key: {}", ep.env_name())));
            }
            (key, ep.base_url, ep.model)
        } else {
            (
                self.resolve_api_key()?,
                self.resolve_base_url(),
                self.model.clone(),
            )
        };
        let url = format!("{base}/chat/completions");
        let preset = preset_for(self.kind);

        let mut body = json!({
            "model": model,
            "messages": messages,
            "tools": tools,
        });
        if !custom && preset.supports_reasoning_effort {
            if let Some(effort) = self.effort {
                let level = match effort {
                    EffortLevel::Low => "low",
                    EffortLevel::Medium => "medium",
                    EffortLevel::High | EffortLevel::XHigh => "high",
                };
                body["reasoning_effort"] = json!(level);
            }
        }

        let agent = crate::http::agent_builder(
            &url,
            std::time::Duration::from_secs(self.http_connect_secs),
            std::time::Duration::from_secs(self.http_read_secs),
        )
        .redirects(0)
        .build();
        let mut req = agent
            .post(&url)
            .set("content-type", "application/json")
            .set("user-agent", "dingo/0.1");
        if let Some(key) = api_key {
            req = req.set("authorization", &format!("Bearer {key}"));
        }
        if self.kind == CliKind::OpenRouter {
            req = req.set("x-title", "Dingo");
        }

        let response = req
            .send_json(body)
            .map_err(|err| map_http_error(self.kind, err))?;
        response
            .into_json::<Value>()
            .map_err(|e| AdapterError::Io(std::io::Error::other(e.to_string())))
    }
}

fn map_http_error(kind: CliKind, err: ureq::Error) -> AdapterError {
    match err {
        ureq::Error::Status(429, resp) => {
            let retry_after = resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(std::time::Duration::from_secs);
            let body = resp.into_string().unwrap_or_default();
            AdapterError::RateLimited {
                retry_after,
                message: if body.is_empty() {
                    format!("{}: HTTP 429 rate limited", kind.binary_name())
                } else {
                    format!("{}: {body}", kind.binary_name())
                },
            }
        }
        ureq::Error::Status(status @ (408 | 500 | 502 | 503 | 504), _) => {
            AdapterError::Transient(format!("{} HTTP {status}", kind.binary_name()))
        }
        ureq::Error::Status(status, resp) => {
            let body = resp.into_string().unwrap_or_default();
            AdapterError::ProcessFailed {
                binary: kind.binary_name().to_owned(),
                exit_code: Some(i32::from(status)),
                stderr: format!("HTTP {status}: {body}"),
            }
        }
        ureq::Error::Transport(t) => {
            AdapterError::Transient(format!("{} transport error: {t}", kind.binary_name()))
        }
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[tool output truncated: showing {end} of {} bytes]",
        &s[..end],
        s.len()
    )
}

impl CliAdapter for OpenAiCompatAdapter {
    fn kind(&self) -> CliKind {
        self.kind
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        if self.kind == CliKind::Ollama && self.model.is_empty() {
            let mut chosen = self.clone();
            chosen.model = self.first_ollama_model()?;
            return chosen.run(request, on_event);
        }
        let cancel_flag = crate::tools::current_run_context().and_then(|ctx| ctx.cancel_flag);
        on_event(AgentEvent::Started {
            cli: self.kind,
            model: Some(self.model.clone()),
            session_id: None,
        });

        let mut system = HARNESS_SYSTEM_PROMPT.to_owned();
        if let Some(extra) = request
            .role_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system.push_str("\n\n");
            system.push_str(extra);
        }

        let tools = openai_tool_schemas();
        let mut messages = vec![
            json!({ "role": "system", "content": system }),
            json!({ "role": "user", "content": request.prompt }),
        ];

        let mut final_text = String::new();
        let max_turns = max_tool_turns();

        for _ in 0..max_turns {
            if cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                return Err(AdapterError::Cancelled);
            }

            let resp = self.call_api(&messages, &tools)?;
            if let Some(usage) = resp.get("usage") {
                let input_tokens = usage
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output_tokens = usage
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_read_tokens = usage
                    .pointer("/prompt_tokens_details/cached_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if input_tokens > 0 || output_tokens > 0 || cache_read_tokens > 0 {
                    on_event(AgentEvent::Usage {
                        // prompt_tokens includes cache hits. Dingo tracks them separately.
                        input_tokens: input_tokens.saturating_sub(cache_read_tokens),
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens: 0,
                        cumulative: false,
                    });
                }
            }

            let message = resp.pointer("/choices/0/message").cloned().ok_or_else(|| {
                AdapterError::ProcessFailed {
                    binary: self.kind.binary_name().to_owned(),
                    exit_code: None,
                    stderr: format!("missing choices[0].message in response: {resp}"),
                }
            })?;

            let reasoning = message["reasoning_content"]
                .as_str()
                .or_else(|| message["reasoning"].as_str())
                .map_or("", str::trim);
            let reasoning_tokens = resp
                .pointer("/usage/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !reasoning.is_empty() || reasoning_tokens > 0 {
                on_event(AgentEvent::Thinking {
                    text: reasoning.to_owned(),
                });
            }

            if let Some(text) = message
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                final_text = text.to_owned();
                on_event(AgentEvent::TextDelta {
                    text: text.to_owned(),
                });
            }

            let tool_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            messages.push(message);

            if tool_calls.is_empty() {
                on_event(AgentEvent::Completed {
                    summary: if final_text.is_empty() {
                        None
                    } else {
                        Some(final_text)
                    },
                });
                return Ok(());
            }

            for call in tool_calls {
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_0")
                    .to_owned();
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let raw_args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let input: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));

                on_event(AgentEvent::ToolCall {
                    name: name.clone(),
                    input: input.clone(),
                });
                let result = execute_tool(&request.working_dir, &name, &input);
                let output = truncate_utf8_bytes(&result.output, MAX_TOOL_OUTPUT_BYTES);
                on_event(AgentEvent::ToolResult {
                    name: name.clone(),
                    output: output.clone(),
                    is_error: result.is_error,
                });
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output,
                }));
            }
        }

        on_event(AgentEvent::Failed {
            message: format!("exceeded maximum tool loop turns ({max_turns})"),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_mock_openai_server(
        responses: Vec<(u16, String)>,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let mut received = String::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                received.push_str(&String::from_utf8_lossy(&raw));
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
            received
        });
        (format!("http://{addr}/v1"), handle)
    }

    #[test]
    fn the_model_that_was_always_used_stays_the_default() {
        let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let picked = pick_ollama_model(names(&["llama4", "qwen2.5-coder:14b"]));
        assert_eq!(picked.as_deref(), Some("qwen2.5-coder:14b"));
        assert_eq!(
            pick_ollama_model(names(&["llama4", "phi5"])).as_deref(),
            Some("llama4")
        );
        assert_eq!(pick_ollama_model(Vec::new()), None);
    }

    #[test]
    fn local_profile_sends_only_the_configured_model_without_default_credentials() {
        let dir = std::env::temp_dir().join(format!("dingo-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (base_url, server) = spawn_mock_openai_server(vec![(200, "{}".into())]);
        let ep = crate::store::endpoints::Endpoint {
            id: format!("test_{}", uuid::Uuid::new_v4().simple()),
            base_url,
            model: "vendor/tool-model".to_owned(),
        };
        crate::store::SqliteStore::open(&dir.join("state.db"))
            .unwrap()
            .save_endpoint(&ep)
            .unwrap();
        let _guard = crate::tools::enter_run_context(crate::tools::ToolRunContext {
            run_id: "profile".into(),
            data_dir: dir.clone(),
            project_root: dir.clone(),
            read_only: true,
            actor: crate::actor::ActorContext::user(),
            max_tool_calls: 1,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: None,
        });
        let adapter = OpenAiCompatAdapter::with_test_setup(
            CliKind::OpenAi,
            "http://127.0.0.1:1".into(),
            Some("default-secret".into()),
            ep.route(),
        );
        adapter.call_api(&[], &[]).unwrap();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions "));
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["model"], ep.model);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn openai_compat_executes_tool_call_and_returns_completion() {
        let dir = std::env::temp_dir().join(format!("dingo-oai-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("hello.txt"), "world\n").expect("write file");

        let turn1 = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "read",
                            "arguments": "{\"path\":\"hello.txt\"}"
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 5 }
        })
        .to_string();
        let turn2 = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Read hello.txt: world"
                }
            }],
            "usage": { "prompt_tokens": 20, "completion_tokens": 8 }
        })
        .to_string();

        let (base_url, server) = spawn_mock_openai_server(vec![(200, turn1), (200, turn2)]);
        let adapter = OpenAiCompatAdapter::with_test_setup(
            CliKind::Ollama,
            base_url,
            None,
            "test-model".to_owned(),
        );

        let mut events = Vec::new();
        adapter
            .run(
                &AdapterRequest {
                    prompt: "read hello.txt".to_owned(),
                    working_dir: dir.clone(),
                    role_instructions: None,
                },
                &mut |e| events.push(e),
            )
            .expect("adapter run");
        server.join().expect("server thread");

        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolCall { name, .. } if name == "read")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolResult { output, is_error: false, .. } if output.contains("world"))));
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::Completed { summary: Some(s) } if s.contains("world"))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn openai_compat_maps_429_to_rate_limited() {
        let (base_url, server) =
            spawn_mock_openai_server(vec![(429, "{\"error\":\"slow down\"}".to_owned())]);
        let adapter = OpenAiCompatAdapter::with_test_setup(
            CliKind::OpenAi,
            base_url,
            Some("sk-test".to_owned()),
            "gpt-5.4".to_owned(),
        );
        let err = adapter
            .run(
                &AdapterRequest {
                    prompt: "hi".to_owned(),
                    working_dir: std::env::temp_dir(),
                    role_instructions: None,
                },
                &mut |_| {},
            )
            .expect_err("expected 429");
        server.join().expect("server thread");

        assert!(
            matches!(err, AdapterError::RateLimited { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn ollama_without_a_model_uses_the_first_one_that_is_installed() {
        let tags = json!({ "models": [
            { "name": "nomic-embed-text:latest", "details": { "family": "nomic-bert" } },
            { "name": "gemma4:12b", "details": { "family": "gemma4" } },
            { "name": "llama3.3:latest", "details": { "family": "llama" } },
        ] })
        .to_string();
        let answer = json!({ "choices": [{ "message": { "content": "Yes." } }] }).to_string();
        let request = AdapterRequest {
            prompt: "hi".to_owned(),
            working_dir: std::env::temp_dir(),
            role_instructions: None,
        };
        let (base_url, server) = spawn_mock_openai_server(vec![(200, tags), (200, answer)]);
        let mut events = Vec::new();
        OpenAiCompatAdapter::with_test_setup(CliKind::Ollama, base_url, None, String::new())
            .run(&request, &mut |e| events.push(e))
            .expect("adapter run");
        let received = server.join().expect("server thread");
        assert!(received.starts_with("GET /api/tags "), "{received}");
        assert!(received.contains(r#""model":"gemma4:12b""#), "{received}");
        assert!(
            matches!(&events[0], AgentEvent::Started { model: Some(m), .. } if m == "gemma4:12b")
        );

        let (base_url, server) =
            spawn_mock_openai_server(vec![(200, r#"{"models":[]}"#.to_owned())]);
        let err =
            OpenAiCompatAdapter::with_test_setup(CliKind::Ollama, base_url, None, String::new())
                .run(&request, &mut |_| {})
                .expect_err("no model");
        server.join().expect("server thread");
        assert!(err.to_string().contains("no model is installed"), "{err}");

        // A port that nothing listens on.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let short = std::time::Duration::from_millis(200);
        assert_eq!(ollama_models_at(&format!("http://{free}/v1"), short), None);
    }

    #[test]
    fn refuseless_default_model_uses_live_model_id() {
        let adapter = OpenAiCompatAdapter::for_kind(CliKind::Refuseless, None);
        assert_eq!(adapter.model, "deepseek-v4.1-flash-abliterated-fast");
    }

    #[test]
    fn openai_compat_separates_reasoning_and_cached_tokens() {
        let reply = |message: Value| {
            json!({
                "choices": [{ "message": message }],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 9,
                    "prompt_tokens_details": { "cached_tokens": 60 },
                    "completion_tokens_details": { "reasoning_tokens": 7 },
                },
            })
            .to_string()
        };
        for (message, expected) in [
            (
                json!({ "content": "Yes.", "reasoning_content": "Compare both." }),
                "Compare both.",
            ),
            (
                json!({ "content": "Yes.", "reasoning": "Compare both." }),
                "Compare both.",
            ),
            (json!({ "content": "Yes." }), ""),
        ] {
            let (base_url, server) = spawn_mock_openai_server(vec![(200, reply(message))]);
            let mut events = Vec::new();
            OpenAiCompatAdapter::with_test_setup(CliKind::Ollama, base_url, None, "m".to_owned())
                .run(
                    &AdapterRequest {
                        prompt: "which?".to_owned(),
                        working_dir: std::env::temp_dir(),
                        role_instructions: None,
                    },
                    &mut |e| events.push(e),
                )
                .expect("adapter run");
            server.join().expect("server thread");
            assert_eq!(
                events[1..],
                [
                    AgentEvent::Usage {
                        input_tokens: 40,
                        output_tokens: 9,
                        cache_read_tokens: 60,
                        cache_write_tokens: 0,
                        cumulative: false,
                    },
                    AgentEvent::Thinking {
                        text: expected.to_owned()
                    },
                    AgentEvent::TextDelta {
                        text: "Yes.".to_owned()
                    },
                    AgentEvent::Completed {
                        summary: Some("Yes.".to_owned())
                    },
                ]
            );
        }
    }
}
