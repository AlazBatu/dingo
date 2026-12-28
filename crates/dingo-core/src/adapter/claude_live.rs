//! One turn of Claude Code over its two-way JSON protocol, the one its own SDK uses.
use super::kept::{message_beside, WORK_IS_GONE};
use super::live::{allowed, answers, as_base64, listed_commands, Ask, Call, Dialog, Input, Pieces};
use super::{classify_cli_failure, AdapterError, AgentEvent, ClaudeStreamParser, ProviderId};
use crate::agent_commands::remember;
use crate::providers::modes::Mode;
use crate::tools::is_run_cancelled;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

pub(super) struct Turn {
    cwd: PathBuf,
    ask: Option<Ask>,
    mode: Mode,
    model: Option<String>,
    parser: ClaudeStreamParser,
    input: Option<Input>,
    /// Text of the present message has reached the chat piece by piece already.
    streamed: bool,
    pieces: Pieces,
    /// What Claude says still runs in the background.
    background: bool,
    session: Option<String>,
    /// The lines of a turn that Claude began by itself, when something in the background ended.
    by_itself: Vec<String>,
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

/// How Claude names the tools of Dingo.
const OWN_TOOLS: &str = "mcp__dingo_session__";

/// What Claude has to ask about in the modes that promise it. A rule to ask counts for more than
/// one that allows, and than the judgment of Claude itself.
pub(super) const fn always_asks(mode: Mode) -> &'static [&'static str] {
    match mode {
        Mode::Plan | Mode::Ask => &[
            "Bash",
            "PowerShell",
            "Edit",
            "Write",
            "NotebookEdit",
            "WebFetch",
            "mcp__*",
        ],
        _ => &[],
    }
}

impl Turn {
    pub(super) fn new(cwd: PathBuf, mode: Mode, model: Option<String>) -> Self {
        Self {
            cwd,
            ask: None,
            mode,
            model,
            parser: ClaudeStreamParser::default(),
            input: None,
            streamed: false,
            pieces: Pieces::default(),
            background: false,
            session: None,
            by_itself: Vec::new(),
        }
    }

    fn send(&mut self, message: &Value) {
        if let Some(input) = &mut self.input {
            input.send(message);
        }
    }

    fn control(&mut self, request: Value) {
        self.send(&json!({"type":"control_request","request_id":"dingo","request":request}));
    }

    fn say(&mut self) {
        let Some(ask) = self.ask.take() else {
            return;
        };
        if ask.mode != self.mode {
            self.mode = ask.mode;
            self.control(json!({"subtype":"set_permission_mode","mode":flag(ask.mode)}));
        }
        if ask.model != self.model {
            self.control(json!({"subtype":"set_model","model":ask.model}));
            self.model = ask.model;
        }
        let mut content = vec![json!({"type":"text","text":ask.prompt})];
        for (kind, path) in ask.pictures {
            if let Some(data) = as_base64(&path) {
                let source = json!({"type":"base64","media_type":kind,"data":data});
                content.push(json!({"type":"image","source":source}));
            }
        }
        self.send(&json!({"type":"user","message":{"role":"user","content":content}}));
    }

    /// Text while Claude still writes it.
    fn stream(&mut self, event: &Value, emit: &mut dyn FnMut(AgentEvent)) {
        match event["type"].as_str() {
            Some("content_block_delta") => {
                if let Some(text) = event["delta"]["text"].as_str() {
                    self.streamed = true;
                    self.pieces.add(text, false, emit);
                }
            }
            // The count in the message itself is from its beginning.
            Some("message_delta") => {
                let written = event["usage"]["output_tokens"].as_u64();
                if let (Some(written), Some(AgentEvent::Usage { output_tokens, .. })) =
                    (written, &mut self.parser.pending_usage)
                {
                    *output_tokens = written.max(*output_tokens);
                }
            }
            _ => {}
        }
    }

    /// Notes what Claude says about its work in the background.
    fn note(&mut self, message: &Value) {
        if let Some(session) = message["session_id"].as_str() {
            self.session = Some(session.to_owned());
        }
        if message["subtype"] == "background_tasks_changed" {
            let tasks = message["tasks"].as_array();
            self.background = tasks.is_some_and(|tasks| !tasks.is_empty());
        }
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
        // Dingo checks the calls of its own tools itself.
        if tool.starts_with(OWN_TOOLS) {
            return Ok(input.clone());
        }
        let call = Call {
            name: &name,
            input: checked,
            summary,
            shown,
            // In the other two modes Dingo has Claude ask about every command.
            judged: match self.mode {
                Mode::Plan => false,
                Mode::Ask => tool != "Bash",
                _ => true,
            },
        };
        allowed(call, self.mode, &self.cwd, waiting).map(|()| input.clone())
    }
}

/// What Claude's own terminal shows beside the answer.
fn notice(message: &Value) -> Option<AgentEvent> {
    // Claude often gets through at once, and nobody has to know.
    const SHORT: u64 = 2;
    let text = match message["subtype"].as_str()? {
        "api_retry" if message["attempt"].as_u64() == Some(SHORT) => {
            let said = message["error"].as_str().unwrap_or_default();
            let status = message["error_status"].as_u64();
            let status = if said == "rate_limit" {
                Some(429)
            } else {
                status
            };
            return Some(super::live::keeps_trying("Claude", status, said));
        }
        "compact_boundary" => return Some(super::live::shortened("Claude")),
        "model_refusal_fallback" => format!(
            "{} refused to answer, so {} goes on.",
            message["original_model"].as_str()?,
            message["fallback_model"].as_str()?
        ),
        _ => return None,
    };
    Some(AgentEvent::Notice { text, again: true })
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
        self.control(json!({"subtype":"initialize"}));
        self.say();
        Ok(())
    }

    fn ask(&mut self, ask: Ask) {
        let prompt = message_beside(&ask.prompt);
        if self.began_by_itself() {
            // Claude is already at it. A message of the user has its turn after that.
            self.ask = prompt.map(|prompt| Ask { prompt, ..ask });
            return;
        }
        let prompt = prompt.unwrap_or_else(|| WORK_IS_GONE.to_owned());
        self.ask = Some(Ask { prompt, ..ask });
        if self.input.is_some() {
            self.say();
        }
    }

    fn add(&mut self, text: &str) -> bool {
        let text = match crate::private_run::is_private() {
            true => crate::private_run::without_pictures(text).0,
            false => text.to_owned(),
        };
        self.send(&json!({"type":"user","message":{"role":"user","content":text}}));
        self.input.is_some()
    }

    fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    fn close(&mut self) {
        self.input = None;
    }

    fn between(&mut self, line: String) {
        let message: Value = serde_json::from_str(&line).unwrap_or_default();
        self.note(&message);
        let begins = message["type"] == "system" && message["subtype"] == "init";
        if begins || self.began_by_itself() {
            self.by_itself.push(line);
        }
    }

    fn began_by_itself(&self) -> bool {
        !self.by_itself.is_empty()
    }

    fn waiting_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.by_itself)
    }

    fn has_work(&self) -> bool {
        self.background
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
        let of_a_subagent = message["parent_tool_use_id"].is_string();
        match message["type"].as_str() {
            Some("control_request") => {
                self.pieces.flush(emit);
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
                self.send(&json!({"type":"control_response","response":response}));
            }
            Some("control_response") => {
                let response = &message["response"];
                if response["subtype"] == "error" {
                    let text = response["error"].as_str().unwrap_or("claude did not start");
                    return Err(classify_cli_failure("claude", None, text, None));
                }
                if let Some(listed) = response["response"]["commands"].as_array() {
                    remember(ProviderId::CLAUDE, listed_commands(listed));
                }
            }
            Some("stream_event") if !of_a_subagent => self.stream(&message["event"], emit),
            kind => {
                self.note(&message);
                self.pieces.flush(emit);
                if kind == Some("system") && !of_a_subagent {
                    notice(&message).into_iter().for_each(&mut *emit);
                }
                let streamed = std::mem::take(&mut self.streamed);
                let mut failed = None;
                for mut event in self.parser.parse_line(line) {
                    match &mut event {
                        AgentEvent::Failed { message } => failed = Some(message.clone()),
                        AgentEvent::TextDelta { .. } if streamed => continue,
                        // What Claude's own subagents write is not its answer, and fills their
                        // context.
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
                    if let Some(message) = failed {
                        let resets_at = (self.parser.limit_resets_at)
                            .filter(|_| super::limits::is_about_a_limit(&message));
                        if let Some(limit) = super::limits::used_up(resets_at, &message) {
                            return Err(limit);
                        }
                        return Err(classify_cli_failure("claude", None, "", Some(&message)));
                    }
                    if self.ask.is_some() {
                        self.say();
                        return Ok(false);
                    }
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    #[test]
    fn what_claudes_terminal_says_beside_the_answer_is_a_notice() {
        let text = |message: Value| match notice(&message) {
            Some(AgentEvent::Notice { text, .. }) => text,
            other => format!("{other:?}"),
        };
        let retry = |attempt: u64, error: &str, status: Value| json!({"subtype":"api_retry","attempt":attempt,"error":error,"error_status":status});
        assert_eq!(text(retry(1, "overloaded", json!(529))), "None");
        assert_eq!(
            text(retry(2, "overloaded", json!(529))),
            "The service of Claude is overloaded. Claude keeps trying, and goes on by itself."
        );
        assert!(text(retry(2, "unknown", Value::Null)).contains("does not answer"));
        assert!(text(retry(2, "server_error", json!(500))).contains("error 500"));
        assert_eq!(text(retry(3, "overloaded", json!(529))), "None");
        assert!(text(json!({"subtype":"compact_boundary"})).contains("Claude shortened"));
        let refused =
            json!({"subtype":"model_refusal_fallback","original_model":"a","fallback_model":"b"});
        assert_eq!(text(refused), "a refused to answer, so b goes on.");
        assert_eq!(text(json!({"subtype":"init"})), "None");
    }
    #[test]
    fn a_used_up_subscription_tells_when_it_works_again() {
        let end = |info: Value, said: &str| {
            let mut turn = Turn::new(PathBuf::from("/tmp"), Mode::Auto, None);
            let lines = [
                json!({"type":"rate_limit_event","rate_limit_info":info,"session_id":"s-1"}),
                json!({"type":"result","subtype":"success","is_error":true,"result":said}),
            ];
            let mut end = Ok(false);
            for line in lines {
                end = turn.receive(&line.to_string(), &AtomicBool::new(false), &mut |_| {});
            }
            end.unwrap_err()
        };
        // 2099-01-05
        let refused =
            json!({"status":"rejected","resetsAt":4_071_306_000_i64,"rateLimitType":"five_hour"});
        let limit = end(refused.clone(), "You've hit your session limit");
        assert!(
            matches!(limit, AdapterError::UsageLimit { resets_at_ms, .. } if resets_at_ms == 4_071_306_000_000),
            "{limit:?}"
        );
        // The turn failed for another reason, or nobody knows how long to wait.
        for other in [
            end(refused, "the tool list is broken"),
            end(
                json!({"status":"rejected"}),
                "You've hit your session limit",
            ),
            end(
                json!({"status":"allowed_warning","resetsAt":4_071_306_000_i64}),
                "You've hit your session limit",
            ),
        ] {
            assert!(
                !matches!(other, AdapterError::UsageLimit { .. }),
                "{other:?}"
            );
        }
    }
}
