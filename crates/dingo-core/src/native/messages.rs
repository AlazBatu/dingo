//! Anthropic's Messages, with an API key or with the sign-in of Claude Code.
//! <https://docs.claude.com/en/api/messages>
use super::stream::Post;
use super::{Call, Emit, End, NativeAgent, Question, Reply, Talk};
use crate::adapter::live::Pieces;
use crate::adapter::{AdapterError, AgentEvent};
use crate::credentials::{
    apply_sliding_cache_control, claude_subscription_headers, claude_subscription_system,
    resolve_claude_tokens, CLAUDE_API_VERSION, CLAUDE_METADATA_USER_ID,
};
use crate::providers::ProviderId;
use serde_json::{json, Value};

const MAX_ANSWER_TOKENS: u64 = 32_000;

pub(super) struct Messages {
    address: String,
    /// `None` with the sign-in of Claude Code.
    key: Option<String>,
    headers: &'static [(&'static str, &'static str)],
    /// The sign-in to use in place of the one of Claude Code.
    token: Option<String>,
    model: String,
    effort: Option<&'static str>,
}

impl Messages {
    pub(super) fn new(agent: &NativeAgent) -> Result<Self, AdapterError> {
        let provider = agent.provider;
        let subscription = provider.id == ProviderId::CLAUDE_OAUTH;
        let from_env = std::env::var("DINGO_CLAUDE_MODEL").ok();
        let from_env = from_env
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty() && provider.id != ProviderId::OPENAI);
        let builtin = subscription || provider.id == ProviderId::ANTHROPIC;
        let model = agent.model.clone().or(from_env.filter(|_| builtin));
        Ok(Self {
            address: agent.address(),
            key: if subscription { None } else { agent.key()? },
            headers: provider.api().map_or(&[], |api| api.headers),
            token: agent.route.key.clone(),
            model: model.unwrap_or_else(|| provider.default_model.to_owned()),
            effort: crate::adapter::effort_cli_arg(agent.effort).filter(|_| provider.takes_effort),
        })
    }
}

/// Claude 5 and later think even when the request has no `thinking` config, so sending the
/// adaptive config only makes the summary readable. On older models it would turn thinking on.
fn thinks_by_default(model: &str) -> bool {
    model
        .strip_prefix("claude-")
        .and_then(|rest| rest.split_once('-'))
        .filter(|(family, _)| family.bytes().all(|b| b.is_ascii_alphabetic()))
        .and_then(|(_, version)| version.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 5)
}

impl Talk for Messages {
    fn model(&self) -> &str {
        &self.model
    }

    fn request(&self, question: &Question) -> Result<Post, AdapterError> {
        // At most four places are cached: the instructions, the tools and the last message.
        let cached = json!({"type":"ephemeral"});
        let mut tools = crate::tools::tool_schemas();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = cached.clone();
        }
        let mut messages = question.history.to_vec();
        apply_sliding_cache_control(&mut messages);
        let own = json!({"type":"text","text":question.system,"cache_control":cached});
        let mut system = vec![own];
        let mut body = json!({
            "model":self.model,"max_tokens":MAX_ANSWER_TOKENS,"messages":messages,"tools":tools,
            "stream":true
        });
        if let Some(effort) = self.effort {
            body["output_config"] = json!({ "effort": effort });
        }
        if thinks_by_default(&self.model) {
            body["thinking"] = json!({"type":"adaptive","display":"summarized"});
        }
        let own = self
            .headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
        let mut headers: Vec<(String, String)> = own.collect();
        headers.push(("anthropic-version".into(), CLAUDE_API_VERSION.into()));
        let url = match &self.key {
            Some(key) => {
                headers.push(("x-api-key".into(), key.clone()));
                format!("{}/v1/messages", self.address)
            }
            None => {
                system.insert(0, claude_subscription_system());
                body["metadata"] = json!({ "user_id": CLAUDE_METADATA_USER_ID });
                // Claude Code can renew it while a long turn runs.
                let token = match &self.token {
                    Some(token) => token.clone(),
                    None => resolve_claude_tokens()
                        .map_err(|e| AdapterError::ProcessFailed {
                            binary: ProviderId::CLAUDE_OAUTH.name().to_owned(),
                            exit_code: None,
                            signal: None,
                            stderr: e.to_string(),
                        })?
                        .access_token()
                        .to_owned(),
                };
                headers.extend(claude_subscription_headers(&token));
                format!("{}/v1/messages?beta=true", self.address)
            }
        };
        body["system"] = json!(system);
        Ok(Post { url, headers, body })
    }

    fn event(&self, body: &mut Value, event: &Value, pieces: &mut Pieces, emit: &mut Emit) {
        let at = event["index"].as_u64().unwrap_or(0) as usize;
        match event["type"].as_str() {
            Some("message_start") => *body = event["message"].clone(),
            Some("content_block_start") => {
                if let Some(content) = body["content"].as_array_mut() {
                    content.push(event["content_block"].clone());
                }
            }
            Some("content_block_delta") => {
                let block = &mut body["content"][at];
                if block.is_null() {
                    return;
                }
                let delta = &event["delta"];
                let mut add = |key: &str, text: &str| {
                    let so_far = block[key].as_str().unwrap_or_default();
                    block[key] = json!(format!("{so_far}{text}"));
                };
                for (kind, thinking) in [("text", false), ("thinking", true)] {
                    if let Some(text) = delta[kind].as_str() {
                        pieces.add(text, thinking, emit);
                        add(kind, text);
                    }
                }
                if let Some(signature) = delta["signature"].as_str() {
                    add("signature", signature);
                }
                if let Some(json) = delta["partial_json"].as_str() {
                    add("partial_json", json);
                }
            }
            Some("content_block_stop") => pieces.flush(emit),
            Some("message_delta") => {
                body["stop_reason"] = event["delta"]["stop_reason"].clone();
                if let Some(usage) = event["usage"].as_object() {
                    for (key, value) in usage {
                        body["usage"][key] = value.clone();
                    }
                }
            }
            _ => {}
        }
    }

    fn is_complete(&self, body: &Value) -> bool {
        body["stop_reason"].is_string()
    }

    fn reply(&self, body: Value, shown: bool, emit: &mut Emit) -> Result<Reply, AdapterError> {
        let Some(content) = body["content"].as_array() else {
            return Err(AdapterError::Transient(
                "the provider sent no answer".to_owned(),
            ));
        };
        let end = match body["stop_reason"].as_str() {
            Some("refusal") => End::Refused,
            Some("max_tokens" | "model_context_window_exceeded") => End::CutOff,
            Some("pause_turn") => End::Paused,
            _ => End::Turn,
        };
        let mut blocks = Vec::new();
        let mut calls = Vec::new();
        let mut text = String::new();
        for block in content {
            let mut block = block.clone();
            match block["type"].as_str() {
                Some("text") => {
                    let said = block["text"].as_str().unwrap_or_default();
                    // The provider takes no empty text back.
                    if said.is_empty() {
                        continue;
                    }
                    if !shown {
                        let text = format!("{said}\n");
                        emit(AgentEvent::TextDelta { text });
                    }
                    text.push_str(said);
                    text.push('\n');
                }
                Some("thinking" | "redacted_thinking") => {
                    let hidden = block["thinking"].as_str().unwrap_or_default().is_empty();
                    if !shown || hidden {
                        emit(crate::adapter::claude_thinking_event(&block));
                    }
                }
                Some("tool_use") => {
                    let raw = block["partial_json"].as_str().map(str::to_owned);
                    let input = match raw.filter(|raw| !raw.trim().is_empty()) {
                        Some(raw) => serde_json::from_str(&raw).map_err(|_| raw),
                        None => Ok(block["input"].clone()),
                    };
                    block["input"] = input.clone().unwrap_or_else(|_| json!({}));
                    if let Some(block) = block.as_object_mut() {
                        block.remove("partial_json");
                    }
                    let own = |key: &str| block[key].as_str().unwrap_or("tool").to_owned();
                    calls.push(Call {
                        id: own("id"),
                        name: own("name"),
                        input,
                    });
                }
                _ => {}
            }
            blocks.push(block);
        }
        let count = |key: &str| body["usage"][key].as_u64().unwrap_or(0);
        let (input, output) = (count("input_tokens"), count("output_tokens"));
        let read = count("cache_read_input_tokens");
        let written = count("cache_creation_input_tokens");
        if body["usage"].is_object() {
            emit(AgentEvent::Usage {
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: read,
                cache_write_tokens: written,
                cumulative: false,
            });
        }
        // The provider does not take a message back that ends before it says something.
        let says = |block: &Value| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        };
        Ok(Reply {
            message: if !blocks.iter().any(says) {
                Value::Null
            } else {
                json!({"role":"assistant","content":blocks})
            },
            text,
            calls,
            end,
            size: input + output + read + written,
        })
    }

    fn user(&self, text: &str, pictures: &[(&'static str, String)]) -> Value {
        let mut content = vec![json!({"type":"text","text":text})];
        content.extend(pictures.iter().map(|(kind, data)| {
            json!({"type":"image","source":{"type":"base64","media_type":kind,"data":data}})
        }));
        json!({"role":"user","content":content})
    }

    fn results(&self, results: &[(&Call, String, bool)]) -> Vec<Value> {
        let result = |(call, output, is_error): &(&Call, String, bool)| json!({"type":"tool_result","tool_use_id":call.id,"content":output,"is_error":is_error});
        let content: Vec<Value> = results.iter().map(result).collect();
        vec![json!({"role":"user","content":content})]
    }

    fn holds_results(&self, message: &Value) -> bool {
        message["content"][0]["type"] == "tool_result"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_models_that_already_think_get_a_thinking_config() {
        for model in ["claude-sonnet-5-5", "claude-opus-5-6", "claude-fable-5"] {
            assert!(super::thinks_by_default(model), "{model}");
        }
        for model in ["claude-sonnet-4-5", "claude-3-5-sonnet-latest", "gpt-5"] {
            assert!(!super::thinks_by_default(model), "{model}");
        }
    }
}
