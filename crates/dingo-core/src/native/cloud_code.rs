//! Google's Cloud Code, which serves Gemini to people signed in with agy.
use super::stream::Post;
use super::{Call, Emit, End, NativeAgent, Question, Reply, Talk};
use crate::adapter::live::Pieces;
use crate::adapter::{AdapterError, AgentEvent};
use crate::antigravity_client::{
    build_generate_content_payload_with_thinking, common_headers, discover_project_id,
    fetch_available_models, gemini_thinking_level, http_agent, normalize_model_id,
    select_default_model,
};
use crate::credentials::resolve_antigravity_token;
use serde_json::{json, Value};

pub(super) struct CloudCode {
    address: String,
    token: String,
    project: Option<String>,
    model: String,
    thinking: Option<&'static str>,
}

impl CloudCode {
    pub(super) fn new(agent: &NativeAgent) -> Result<Self, AdapterError> {
        let address = agent.address();
        let client = http_agent(&address, agent.connect.as_secs(), agent.read.as_secs());
        let own_route = agent.route.key.is_some();
        let token = match &agent.route.key {
            Some(token) => token.clone(),
            None => resolve_antigravity_token().map_err(|e| agent.failure(&e.to_string()))?,
        };
        let project = (!own_route)
            .then(|| discover_project_id(&client, &address, &token))
            .flatten();
        let named = agent
            .model
            .clone()
            .or(std::env::var("DINGO_ANTIGRAVITY_MODEL").ok());
        let named = named.map(|model| normalize_model_id(&model));
        let model = match named.filter(|model| !model.is_empty()) {
            Some(model) => model,
            None => fetch_available_models(&client, &address, &token, project.as_deref())
                .map(|models| select_default_model(&models))
                .map_err(|e| AdapterError::Transient(format!("antigravity: {e}")))?,
        };
        Ok(Self {
            address,
            token,
            project,
            model,
            thinking: crate::adapter::effort_cli_arg(agent.effort).and_then(gemini_thinking_level),
        })
    }
}

/// Gemini refuses a whole request for a word of a schema that it does not know.
fn without_unknown_words(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            fields.remove("additionalProperties");
            fields.values_mut().for_each(without_unknown_words);
        }
        Value::Array(items) => items.iter_mut().for_each(without_unknown_words),
        _ => {}
    }
}

fn tools() -> Value {
    let tools = crate::tools::tool_schemas().into_iter().map(|mut tool| {
        without_unknown_words(&mut tool["input_schema"]);
        json!({"name":tool["name"],"description":tool["description"],"parameters":tool["input_schema"]})
    });
    tools.collect::<Vec<_>>().into()
}

impl Talk for CloudCode {
    fn model(&self) -> &str {
        &self.model
    }

    fn request(&self, question: &Question) -> Result<Post, AdapterError> {
        Ok(Post {
            url: format!("{}/v1internal:streamGenerateContent?alt=sse", self.address),
            headers: common_headers(&self.token),
            body: build_generate_content_payload_with_thinking(
                &self.model,
                self.project.as_deref(),
                question.system,
                question.history,
                tools(),
                self.thinking,
            ),
        })
    }

    fn event(&self, body: &mut Value, event: &Value, pieces: &mut Pieces, emit: &mut Emit) {
        let event = event.get("response").unwrap_or(event);
        if body.is_null() {
            *body = json!({"candidates":[{"content":{"parts":[]}}]});
        }
        if event["usageMetadata"].is_object() {
            body["usageMetadata"] = event["usageMetadata"].clone();
        }
        let candidate = &event["candidates"][0];
        if candidate["finishReason"].is_string() {
            body["candidates"][0]["finishReason"] = candidate["finishReason"].clone();
        }
        let Some(all) = body["candidates"][0]["content"]["parts"].as_array_mut() else {
            return;
        };
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(text) = part["text"].as_str() {
                pieces.add(text, part["thought"] == true, emit);
            }
            // Parts go back as they came, since a signature belongs to its part. Plain text
            // needs no part for each word.
            let plain = |part: &Value| {
                part.as_object()
                    .is_some_and(|p| p.len() == 1 && p.contains_key("text"))
            };
            match all.last_mut() {
                Some(last) if plain(last) && plain(part) => {
                    let joined = [&*last, part].map(|p| p["text"].as_str().unwrap_or_default());
                    let joined = joined.concat();
                    last["text"] = json!(joined);
                }
                _ => all.push(part.clone()),
            }
        }
    }

    fn is_complete(&self, body: &Value) -> bool {
        body["candidates"][0]["finishReason"].is_string()
    }

    fn reply(&self, body: Value, shown: bool, emit: &mut Emit) -> Result<Reply, AdapterError> {
        let body = body.get("response").unwrap_or(&body);
        let count = |key: &str| body["usageMetadata"][key].as_u64().unwrap_or(0);
        let (sent, cached) = (count("promptTokenCount"), count("cachedContentTokenCount"));
        let thought = count("thoughtsTokenCount");
        let written = count("candidatesTokenCount") + thought;
        if sent + written > 0 {
            emit(AgentEvent::Usage {
                input_tokens: sent.saturating_sub(cached),
                output_tokens: written,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
                cumulative: false,
            });
        }
        let candidate = &body["candidates"][0];
        let parts = candidate["content"]["parts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let (text, thoughts) = crate::credentials::split_gemini_parts(&parts);
        let thoughts = thoughts.trim();
        if (!shown && !thoughts.is_empty()) || (thoughts.is_empty() && thought > 0) {
            emit(AgentEvent::Thinking {
                text: thoughts.to_owned(),
            });
        }
        if !shown && !text.is_empty() {
            emit(AgentEvent::TextDelta {
                text: format!("{text}\n"),
            });
        }
        let calls: Vec<Call> = parts
            .iter()
            .filter_map(|part| part.get("functionCall"))
            .map(|call| Call {
                id: call["id"].as_str().unwrap_or_default().to_owned(),
                name: call["name"].as_str().unwrap_or("tool").to_owned(),
                input: Ok(call.get("args").cloned().unwrap_or_else(|| json!({}))),
            })
            .collect();
        let end = match candidate["finishReason"].as_str() {
            Some("MAX_TOKENS") => End::CutOff,
            Some("SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST") if parts.is_empty() => End::Refused,
            _ => End::Turn,
        };
        Ok(Reply {
            message: if parts.is_empty() {
                Value::Null
            } else {
                json!({"role":"model","parts":parts})
            },
            text,
            calls,
            end,
            size: sent + written,
        })
    }

    fn user(&self, text: &str, pictures: &[(&'static str, String)]) -> Value {
        let mut parts = vec![json!({ "text": text })];
        parts.extend(
            pictures
                .iter()
                .map(|(kind, data)| json!({"inlineData":{"mimeType":kind,"data":data}})),
        );
        json!({"role":"user","parts":parts})
    }

    fn results(&self, results: &[(&Call, String, bool)]) -> Vec<Value> {
        let result = |(call, output, is_error): &(&Call, String, bool)| {
            let mut answer =
                json!({"name":call.name,"response":{"output":output,"isError":is_error}});
            if !call.id.is_empty() {
                answer["id"] = json!(call.id);
            }
            json!({ "functionResponse": answer })
        };
        let parts: Vec<Value> = results.iter().map(result).collect();
        vec![json!({"role":"user","parts":parts})]
    }

    fn holds_results(&self, message: &Value) -> bool {
        message["parts"][0].get("functionResponse").is_some()
    }
}
