//! OpenAI's Chat Completions. <https://platform.openai.com/docs/api-reference/chat>
use super::stream::Post;
use super::{Call, Emit, End, NativeAgent, Question, Reply, Talk};
use crate::adapter::live::Pieces;
use crate::adapter::{AdapterError, AgentEvent};
use crate::config::EffortLevel;
use crate::providers::ProviderId;
use serde_json::{json, Value};

pub(super) struct Chat {
    address: String,
    key: Option<String>,
    headers: &'static [(&'static str, &'static str)],
    model: String,
    effort: Option<&'static str>,
}

impl Chat {
    pub(super) fn new(agent: &NativeAgent) -> Result<Self, AdapterError> {
        let provider = agent.provider;
        let model = agent.model.as_deref().unwrap_or(provider.default_model);
        // An address of the user, saved under a name in the settings.
        if provider.id == ProviderId::OPENAI && model.starts_with('@') {
            return Self::saved(agent, model);
        }
        let effort = match agent.effort.filter(|_| provider.takes_effort) {
            Some(EffortLevel::Low) => Some("low"),
            Some(EffortLevel::Medium) => Some("medium"),
            Some(EffortLevel::High | EffortLevel::XHigh) => Some("high"),
            None => None,
        };
        let mut chat = Self {
            address: agent.address(),
            key: agent.key()?,
            headers: provider.api().map_or(&[], |api| api.headers),
            model: model.to_owned(),
            effort,
        };
        if chat.model.is_empty() {
            chat.model = chat.first_model(agent)?;
        }
        Ok(chat)
    }

    fn saved(agent: &NativeAgent, model: &str) -> Result<Self, AdapterError> {
        let fail = |message: String| agent.failure(&message);
        let data = match crate::tools::current_run_context() {
            Some(ctx) => ctx.data_dir,
            None => crate::config::resolve_data_dir().map_err(|e| fail(e.to_string()))?,
        };
        let saved = crate::store::SqliteStore::open(&data.join("state.db"))
            .and_then(|db| db.endpoint_for(model))
            .map_err(|e| fail(e.to_string()))?;
        saved.validate().map_err(|e| fail(e.to_string()))?;
        let key = saved.key();
        if key.is_none() && saved.base_url.starts_with("https://") {
            return Err(fail(format!("missing profile key: {}", saved.env_name())));
        }
        Ok(Self {
            address: saved.base_url,
            key,
            headers: &[],
            model: saved.model,
            effort: None,
        })
    }

    /// The model of a server that says itself what it has.
    fn first_model(&self, agent: &NativeAgent) -> Result<String, AdapterError> {
        let id = agent.provider.id;
        if id == ProviderId::OLLAMA {
            return super::super::ollama::first_model(&self.address, agent.connect);
        }
        let list = crate::http::agent_builder(&self.address, agent.connect, agent.read)
            .build()
            .get(&format!("{}/models", self.address))
            .set(
                "authorization",
                &format!("Bearer {}", self.key.as_deref().unwrap_or("none")),
            )
            .call()
            .map_err(|err| {
                AdapterError::Transient(format!("{id} does not list its models: {err}"))
            })?;
        let list: Value = list.into_json()?;
        let first = list["data"][0]["id"].as_str().map(str::to_owned);
        first.ok_or_else(|| agent.failure("name a model: the provider lists none"))
    }
}

fn tools() -> Vec<Value> {
    crate::tools::tool_schemas()
        .into_iter()
        .map(|tool| {
            json!({"type":"function","function":{
                "name":tool["name"],"description":tool["description"],"parameters":tool["input_schema"]
            }})
        })
        .collect()
}

impl Talk for Chat {
    fn model(&self) -> &str {
        &self.model
    }

    fn request(&self, question: &Question) -> Result<Post, AdapterError> {
        let mut messages = vec![json!({"role":"system","content":question.system})];
        messages.extend_from_slice(question.history);
        let mut body = json!({
            "model":self.model,"messages":messages,"tools":tools(),
            "stream":true,"stream_options":{"include_usage":true}
        });
        if let Some(effort) = self.effort {
            body["reasoning_effort"] = json!(effort);
        }
        let own = self
            .headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
        let mut headers: Vec<(String, String)> = own.collect();
        headers.push((
            "user-agent".into(),
            concat!("dingo/", env!("CARGO_PKG_VERSION")).into(),
        ));
        if let Some(key) = &self.key {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        Ok(Post {
            url: format!("{}/chat/completions", self.address),
            headers,
            body,
        })
    }

    fn event(&self, body: &mut Value, event: &Value, pieces: &mut Pieces, emit: &mut Emit) {
        if body.is_null() {
            *body = json!({"choices":[{"message":{"role":"assistant","content":""}}]});
        }
        // It comes with the last event, or grows with each.
        if event["usage"].is_object() {
            body["usage"] = event["usage"].clone();
        }
        let choice = &event["choices"][0];
        if choice["finish_reason"].is_string() {
            body["choices"][0]["finish_reason"] = choice["finish_reason"].clone();
        }
        let message = &mut body["choices"][0]["message"];
        let Some(delta) = choice["delta"].as_object() else {
            return;
        };
        for (key, value) in delta {
            // Some send a thought under both names.
            if key == "reasoning" && delta.get("reasoning_content").is_some_and(Value::is_string) {
                continue;
            }
            match (key.as_str(), value) {
                ("tool_calls", Value::Array(calls)) => add_calls(message, calls),
                ("content" | "reasoning_content" | "reasoning", Value::String(text)) => {
                    pieces.add(text, key != "content", emit);
                    let so_far = message[key].as_str().unwrap_or_default();
                    message[key] = json!(format!("{so_far}{text}"));
                }
                // What a provider needs back, such as the signature of a thought.
                ("reasoning_details", Value::Array(new)) => match &mut message[key] {
                    Value::Array(all) => all.extend(new.iter().cloned()),
                    all => *all = json!(new),
                },
                _ => {}
            }
        }
    }

    fn is_complete(&self, body: &Value) -> bool {
        body["choices"][0]["finish_reason"].is_string()
    }

    fn reply(&self, body: Value, shown: bool, emit: &mut Emit) -> Result<Reply, AdapterError> {
        let count = |path: &str| body.pointer(path).and_then(Value::as_u64).unwrap_or(0);
        let sent = count("/usage/prompt_tokens");
        let cached = count("/usage/prompt_tokens_details/cached_tokens")
            .max(count("/usage/prompt_cache_hit_tokens"));
        let written = count("/usage/completion_tokens");
        let message = &body["choices"][0]["message"];
        if !message.is_object() {
            return Err(AdapterError::Transient(format!(
                "the provider sent no answer: {}",
                body.to_string().chars().take(300).collect::<String>()
            )));
        }
        let thoughts = ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|key| message[*key].as_str())
            .map_or("", str::trim);
        let hidden = count("/usage/completion_tokens_details/reasoning_tokens") > 0;
        if (!shown && !thoughts.is_empty()) || (thoughts.is_empty() && hidden) {
            emit(AgentEvent::Thinking {
                text: thoughts.to_owned(),
            });
        }
        let text = message["content"].as_str().unwrap_or_default().to_owned();
        if !shown && !text.is_empty() {
            emit(AgentEvent::TextDelta { text: text.clone() });
        }
        if sent + written > 0 {
            emit(AgentEvent::Usage {
                input_tokens: sent.saturating_sub(cached),
                output_tokens: written,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
                cumulative: false,
            });
        }
        let mut message = message.clone();
        message["role"] = json!("assistant");
        let mut calls = Vec::new();
        for (at, call) in message["tool_calls"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            // Some servers give no id, and the result has to name one.
            if call["id"].as_str().map_or(true, str::is_empty) {
                call["id"] = json!(format!("call_{at}"));
            }
            // Nor would the provider take a call without a name again.
            if call["function"]["name"]
                .as_str()
                .map_or(true, str::is_empty)
            {
                call["function"]["name"] = json!("unnamed");
            }
            let raw = match &call["function"]["arguments"] {
                Value::String(raw) if raw.trim().is_empty() => "{}".to_owned(),
                Value::String(raw) => raw.clone(),
                Value::Null => "{}".to_owned(),
                object => object.to_string(),
            };
            let input = serde_json::from_str::<Value>(&raw)
                .ok()
                .filter(Value::is_object);
            // The provider would refuse the whole conversation for it from now on.
            call["function"]["arguments"] = json!(input.as_ref().map_or("{}", |_| raw.as_str()));
            calls.push(Call {
                id: call["id"].as_str().unwrap_or_default().to_owned(),
                name: call["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                input: input.ok_or(raw),
            });
        }
        if calls.is_empty() {
            if let Some(message) = message.as_object_mut() {
                message.remove("tool_calls");
            }
        }
        Ok(Reply {
            // An empty answer is none.
            message: if calls.is_empty() && text.is_empty() {
                Value::Null
            } else {
                message
            },
            text,
            calls,
            end: match body["choices"][0]["finish_reason"].as_str() {
                Some("length") => End::CutOff,
                Some("content_filter") => End::Refused,
                _ => End::Turn,
            },
            size: sent + written,
        })
    }

    fn user(&self, text: &str, pictures: &[(&'static str, String)]) -> Value {
        if pictures.is_empty() {
            return json!({"role":"user","content":text});
        }
        let mut content = vec![json!({"type":"text","text":text})];
        content.extend(pictures.iter().map(|(kind, data)| {
            json!({"type":"image_url","image_url":{"url":format!("data:{kind};base64,{data}")}})
        }));
        json!({"role":"user","content":content})
    }

    fn results(&self, results: &[(&Call, String, bool)]) -> Vec<Value> {
        let result = |(call, output, _): &(&Call, String, bool)| json!({"role":"tool","tool_call_id":call.id,"content":output});
        results.iter().map(result).collect()
    }

    fn holds_results(&self, message: &Value) -> bool {
        message["role"] == "tool"
    }
}

/// Puts the pieces of tool calls together. Each names its place, and only the first has the name.
fn add_calls(message: &mut Value, pieces: &[Value]) {
    if !message["tool_calls"].is_array() {
        message["tool_calls"] = json!([]);
    }
    let Some(calls) = message["tool_calls"].as_array_mut() else {
        return;
    };
    for piece in pieces {
        let new_id = piece["id"].as_str().filter(|id| !id.is_empty());
        // A server that counts nothing sends each call whole.
        let at = match piece["index"].as_u64() {
            Some(at) => at as usize,
            None if new_id.is_some() || calls.is_empty() => calls.len(),
            None => calls.len() - 1,
        };
        // The number comes from the provider.
        if at > calls.len() + 64 {
            continue;
        }
        while calls.len() <= at {
            calls.push(json!({"id":"","type":"function","function":{"name":"","arguments":""}}));
        }
        let call = &mut calls[at];
        if let Some(id) = new_id {
            call["id"] = json!(id);
        }
        // Gemini's thoughts belong to the call.
        if let Some(extra) = piece.get("extra_content") {
            call["extra_content"] = extra.clone();
        }
        let function = &piece["function"];
        if let Some(name) = function["name"].as_str().filter(|name| !name.is_empty()) {
            call["function"]["name"] = json!(name);
        }
        let more = match &function["arguments"] {
            Value::String(more) => more.clone(),
            Value::Null => continue,
            object => object.to_string(),
        };
        let so_far = call["function"]["arguments"].as_str().unwrap_or_default();
        call["function"]["arguments"] = json!(format!("{so_far}{more}"));
    }
}
