//! What Codex does, as events of Dingo. `codex exec` writes `web_search`, the app server `webSearch`.

use super::AgentEvent;
use serde_json::{json, Value};
use std::path::Path;

/// `webSearch` as `web_search`.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

pub(super) fn kind(item: &Value) -> String {
    snake(item["type"].as_str().unwrap_or_default())
}

/// The field `name`, in either spelling.
fn field<'a>(item: &'a Value, name: &str) -> &'a Value {
    let found = item.as_object().and_then(|fields| {
        fields
            .iter()
            .find(|(key, _)| snake(key) == name)
            .map(|(_, value)| value)
    });
    found.unwrap_or(&Value::Null)
}

/// `codex exec` puts the summary in `text`, app-server in `summary` as strings or
/// `summary_text` parts. Encrypted reasoning has neither.
fn reasoning_text(item: &Value) -> String {
    if let Some(text) = item["text"].as_str() {
        return text.trim().to_owned();
    }
    let parts = item["summary"].as_array().into_iter().flatten();
    parts
        .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The tool behind a finished or running step, by the name other agents use for it, and its input.
/// `None` for what is no call of a tool.
pub(super) fn call(item: &Value) -> Option<(String, Value)> {
    let (name, input) = match kind(item).as_str() {
        "command_execution" => ("bash", json!({ "command": item["command"] })),
        "mcp_tool_call" => {
            let tool = item["tool"].as_str().unwrap_or("tool");
            let name = match item["server"].as_str() {
                Some(super::DELEGATE_SESSION_SERVER) | None => tool.to_owned(),
                Some(server) => format!("mcp__{server}__{tool}"),
            };
            return Some((name, item["arguments"].clone()));
        }
        "dynamic_tool_call" => {
            let name = item["tool"].as_str().unwrap_or("tool").to_owned();
            return Some((name, item["arguments"].clone()));
        }
        "web_search" => {
            let action = &item["action"];
            match action["url"].as_str() {
                Some(url) => ("web_fetch", json!({ "url": url })),
                None => {
                    let query = [&item["query"], &action["query"], &action["queries"][0]]
                        .into_iter()
                        .find_map(|query| query.as_str().filter(|text| !text.is_empty()));
                    ("web_search", json!({ "query": query? }))
                }
            }
        }
        "image_view" => ("view_image", json!({ "path": item["path"] })),
        "image_generation" => {
            let prompt = field(item, "revised_prompt").as_str();
            let input = prompt.map_or_else(|| json!({}), |prompt| json!({ "prompt": prompt }));
            ("generate_image", input)
        }
        "collab_agent_tool_call" => {
            let name = snake(item["tool"].as_str().unwrap_or("agent"));
            let name = if name == "wait" { "wait_agent" } else { &name };
            let mut input = json!({});
            for key in ["prompt", "model"] {
                if item[key].is_string() {
                    input[key] = item[key].clone();
                }
            }
            return Some((name.to_owned(), input));
        }
        _ => return None,
    };
    Some((name.to_owned(), input))
}

/// What the step of [`call`] gave, and whether it failed.
fn result(item: &Value) -> (String, bool) {
    let status = item["status"].as_str().unwrap_or_default();
    let mut failed = matches!(status, "failed" | "declined" | "interrupted");
    let output = match kind(item).as_str() {
        "command_execution" => {
            failed |= field(item, "exit_code").as_i64().unwrap_or(0) != 0;
            let output = field(item, "aggregated_output").as_str();
            match output.unwrap_or_default() {
                "" if status == "declined" => "permission denied".to_owned(),
                output => output.to_owned(),
            }
        }
        "mcp_tool_call" => {
            let result = &item["result"];
            let error = item["error"]["message"].as_str();
            failed |= error.is_some() || *field(result, "is_error") == true;
            error.map_or_else(|| texts(&result["content"]), str::to_owned)
        }
        "dynamic_tool_call" => {
            failed |= item["success"] == false;
            texts(field(item, "content_items"))
        }
        "web_search" => found(&item["results"]),
        "image_generation" => {
            failed |= !item["failure"].is_null();
            match (item["failure"]["type"].as_str(), field(item, "saved_path")) {
                (Some(reason), _) => reason.to_owned(),
                (None, Value::String(path)) => {
                    let kept = super::live::keep_picture(Path::new(path));
                    format!(
                        "[image: {}]",
                        kept.as_deref().unwrap_or(Path::new(path)).display()
                    )
                }
                _ => String::new(),
            }
        }
        "collab_agent_tool_call" => {
            let agents = field(item, "agents_states").as_object();
            agents
                .into_iter()
                .flat_map(|agents| agents.values())
                .filter_map(|agent| agent["message"].as_str().or(agent["status"].as_str()))
                .collect::<Vec<_>>()
                .join("\n\n")
        }
        _ => String::new(),
    };
    (output, failed)
}

fn texts(parts: &Value) -> String {
    let parts = parts.as_array().into_iter().flatten();
    parts
        .map(|part| part["text"].as_str().unwrap_or("[not text]"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The pages of a search, one per line.
fn found(results: &Value) -> String {
    let results = results.as_array().into_iter().flatten();
    results
        .map(|page| {
            let place = page["url"].as_str().or(page["domain"].as_str());
            [page["title"].as_str(), place, page["snippet"].as_str()]
                .into_iter()
                .flatten()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" - ")
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The events of a finished step.
pub(super) fn finished(item: &Value, emit: &mut dyn FnMut(AgentEvent)) {
    match kind(item).as_str() {
        "agent_message" | "plan" => {
            if let Some(text) = item["text"].as_str().filter(|text| !text.is_empty()) {
                emit(AgentEvent::TextDelta {
                    text: text.to_owned(),
                });
            }
        }
        "reasoning" => emit(AgentEvent::Thinking {
            text: reasoning_text(item),
        }),
        "context_compaction" => emit(super::live::shortened("Codex")),
        "file_change" => {
            let is_error = matches!(item["status"].as_str(), Some("failed" | "declined"));
            for change in item["changes"].as_array().into_iter().flatten() {
                emit(AgentEvent::ToolCall {
                    name: "edit".to_owned(),
                    input: json!({ "path": change["path"] }),
                });
                emit(AgentEvent::ToolResult {
                    name: "edit".to_owned(),
                    output: change["diff"].as_str().unwrap_or_default().to_owned(),
                    is_error,
                });
            }
        }
        _ => {
            if let Some((name, input)) = call(item) {
                emit(AgentEvent::ToolCall {
                    name: name.clone(),
                    input,
                });
                let (output, is_error) = result(item);
                emit(AgentEvent::ToolResult {
                    name,
                    output,
                    is_error,
                });
            }
        }
    }
}

/// The plan Codex keeps, as the list that other agents write.
pub(super) fn plan(steps: &Value, emit: &mut dyn FnMut(AgentEvent)) {
    let steps = steps.as_array().into_iter().flatten();
    let todos: Vec<Value> = steps
        .map(|step| {
            let status = snake(step["status"].as_str().unwrap_or("pending"));
            json!({ "content": step["step"], "status": status })
        })
        .collect();
    super::live::todo_list(todos, emit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(item: Value) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        finished(&item, &mut |event| events.push(event));
        events
    }

    fn step(name: &str, input: Value, output: &str, is_error: bool) -> Vec<AgentEvent> {
        vec![
            AgentEvent::ToolCall {
                name: name.to_owned(),
                input,
            },
            AgentEvent::ToolResult {
                name: name.to_owned(),
                output: output.to_owned(),
                is_error,
            },
        ]
    }

    #[test]
    fn every_tool_of_codex_is_a_step_in_the_chat() {
        for (item, expected) in [
            (
                json!({"type":"webSearch","query":"rust","action":{"type":"search","query":"rust"},
                    "results":[{"type":"text_result","domain":"rust-lang.org","snippet":"A language"}]}),
                step(
                    "web_search",
                    json!({"query":"rust"}),
                    "rust-lang.org - A language",
                    false,
                ),
            ),
            (
                json!({"type":"web_search","query":"rust"}),
                step("web_search", json!({"query":"rust"}), "", false),
            ),
            (
                json!({"type":"webSearch","query":"","action":{"type":"openPage","url":"https://a.b"}}),
                step("web_fetch", json!({"url":"https://a.b"}), "", false),
            ),
            (
                json!({"type":"imageView","path":"/a.png"}),
                step("view_image", json!({"path":"/a.png"}), "", false),
            ),
            (
                json!({"type":"imageGeneration","status":"completed","revisedPrompt":"a dog","savedPath":"/no/a.png"}),
                step(
                    "generate_image",
                    json!({"prompt":"a dog"}),
                    "[image: /no/a.png]",
                    false,
                ),
            ),
            (
                json!({"type":"mcpToolCall","server":"docs","tool":"find","arguments":{"q":1},"status":"completed",
                    "result":{"content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]}}),
                step("mcp__docs__find", json!({"q":1}), "one\ntwo", false),
            ),
            (
                json!({"type":"mcpToolCall","server":"docs","tool":"find","arguments":{},"status":"failed","error":{"message":"gone"}}),
                step("mcp__docs__find", json!({}), "gone", true),
            ),
            (
                json!({"type":"mcpToolCall","server":"dingo_session","tool":"list_runs","arguments":{},"status":"completed","result":{"content":[]}}),
                step("list_runs", json!({}), "", false),
            ),
            (
                json!({"type":"collabAgentToolCall","tool":"spawnAgent","prompt":"Say PING","model":null,"status":"completed",
                    "agentsStates":{"t":{"status":"completed","message":"PING"}}}),
                step("spawn_agent", json!({"prompt":"Say PING"}), "PING", false),
            ),
        ] {
            assert_eq!(events(item.clone()), expected, "{item}");
        }
    }

    #[test]
    fn the_plan_of_codex_is_a_todo_list() {
        let mut events = Vec::new();
        let steps =
            json!([{"step":"Look","status":"completed"},{"step":"Build","status":"inProgress"}]);
        plan(&steps, &mut |event| events.push(event));
        let todos = json!({"todos":[{"content":"Look","status":"completed"},{"content":"Build","status":"in_progress"}]});
        assert_eq!(events, step("todo_write", todos, "", false));
    }
}
