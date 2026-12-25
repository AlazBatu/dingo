//! One turn of Claude Code over its two-way JSON protocol, the one its own SDK uses.
use super::live::{allowed, answers, Call, Dialog, Input};
use super::{classify_cli_failure, AdapterError, AgentEvent, ClaudeStreamParser};
use crate::provider_modes::Mode;
use crate::tools::is_run_cancelled;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

pub(super) struct Turn {
    pub cwd: PathBuf,
    pub mode: Mode,
    pub prompt: String,
    pub pictures: Vec<(&'static str, String)>,
    pub parser: ClaudeStreamParser,
    pub input: Option<Input>,
}

/// The name of a mode on the command line of `claude`.
pub(super) const fn flag(mode: Mode) -> &'static str {
    match mode {
        Mode::Plan => "plan",
        Mode::Ask => "manual",
        Mode::Edits => "acceptEdits",
        Mode::Auto => "auto",
        Mode::Full => "bypassPermissions",
    }
}

impl Turn {
    fn send(&mut self, message: Value) -> Result<(), AdapterError> {
        self.input
            .as_mut()
            .ok_or_else(|| classify_cli_failure("claude", None, "the connection is closed", None))?
            .send(&message);
        Ok(())
    }

    fn decide(&self, request: &Value, waiting: &AtomicBool) -> Result<Value, String> {
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        if tool == "AskUserQuestion" {
            let mut answered = input.clone();
            answered["answers"] = answers(&input["questions"], waiting)?;
            return Ok(answered);
        }
        let (name, checked) = in_dingos_terms(tool, input);
        let about = request["description"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| input["command"].as_str())
            .or_else(|| input["file_path"].as_str())
            .or_else(|| input["url"].as_str())
            .unwrap_or("wants to run");
        let summary = match (tool, input["command"].as_str()) {
            ("ExitPlanMode", _) => "Start with this plan?".to_owned(),
            (_, Some(command)) => format!("bash: {command}"),
            _ => format!("{tool}: {about}"),
        };
        let mut shown = input.clone();
        if let (Some(reason), true) = (request["decision_reason"].as_str(), shown.is_object()) {
            shown["reason"] = json!(reason);
        }
        // Claude weighs its calls itself in this mode. What it still asks about is not harmless.
        let mode = match self.mode {
            Mode::Auto => Mode::Ask,
            mode => mode,
        };
        let call = Call {
            name: &name,
            input: checked,
            summary,
            shown,
        };
        allowed(call, mode, &self.cwd, waiting).map(|()| input.clone())
    }
}

/// What Dingo calls a call of Claude Code, so that the rules of a project apply to every agent.
fn in_dingos_terms(tool: &str, input: &Value) -> (String, Value) {
    let path = ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| input[*key].as_str());
    let name = match tool {
        "Bash" => return ("bash".into(), json!({"command": input["command"]})),
        "WebFetch" => return ("web_fetch".into(), json!({"url": input["url"]})),
        "WebSearch" => return ("web_search".into(), json!({"query": input["query"]})),
        "Read" | "NotebookRead" => "read",
        "Grep" => "grep",
        "Glob" | "LS" => "glob",
        "Write" => "write",
        "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
        _ => return (tool.to_owned(), input.clone()),
    };
    let input = path.map_or_else(|| input.clone(), |path| json!({ "path": path }));
    (name.to_owned(), input)
}

impl Dialog for Turn {
    fn open(&mut self, input: Input) -> Result<(), AdapterError> {
        self.input = Some(input);
        self.send(json!({"type":"control_request","request_id":"start","request":{"subtype":"initialize"}}))?;
        let mut content = vec![json!({"type":"text","text":self.prompt})];
        for (kind, data) in std::mem::take(&mut self.pictures) {
            let source = json!({"type":"base64","media_type":kind,"data":data});
            content.push(json!({"type":"image","source":source}));
        }
        self.send(json!({"type":"user","message":{"role":"user","content":content}}))
    }

    fn receive(
        &mut self,
        line: &str,
        waiting: &AtomicBool,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, AdapterError> {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        match message["type"].as_str() {
            Some("control_request") => {
                let request = &message["request"];
                let id = &message["request_id"];
                let response = if request["subtype"] == "can_use_tool" {
                    let answer = match self.decide(request, waiting) {
                        Ok(input) => json!({"behavior":"allow","updatedInput":input}),
                        Err(reason) => json!({"behavior":"deny","message":reason}),
                    };
                    json!({"subtype":"success","request_id":id,"response":answer})
                } else {
                    json!({"subtype":"error","request_id":id,"error":"Dingo does not support this"})
                };
                if is_run_cancelled() {
                    return Err(AdapterError::Cancelled);
                }
                self.send(json!({"type":"control_response","response":response}))?;
            }
            Some("control_response") => {
                let response = &message["response"];
                if response["subtype"] == "error" {
                    let text = response["error"].as_str().unwrap_or("claude did not start");
                    return Err(classify_cli_failure("claude", None, text, None));
                }
            }
            kind => {
                let mut failed = None;
                // What Claude's own subagents write is not its answer, and fills their context.
                let of_a_subagent = message["parent_tool_use_id"].is_string();
                for mut event in self.parser.parse_line(line) {
                    match &mut event {
                        AgentEvent::Failed { message } => failed = Some(message.clone()),
                        AgentEvent::TextDelta { .. } | AgentEvent::Thinking { .. }
                            if of_a_subagent =>
                        {
                            continue
                        }
                        AgentEvent::Usage { cumulative, .. } if of_a_subagent => *cumulative = true,
                        _ => {}
                    }
                    emit(event);
                }
                if kind == Some("result") {
                    for event in self.parser.flush() {
                        emit(event);
                    }
                    self.input.take();
                    return match failed {
                        Some(message) => {
                            Err(classify_cli_failure("claude", None, "", Some(&message)))
                        }
                        None => Ok(true),
                    };
                }
            }
        }
        Ok(false)
    }
}
