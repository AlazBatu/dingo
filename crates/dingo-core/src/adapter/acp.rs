//! One turn over the Agent Client Protocol, which OpenCode and agy speak.
//! <https://agentclientprotocol.com>
use super::agy_log::AgyLog;
use super::kept::{message_beside, WORK_IS_GONE};
use super::live::{allowed, as_base64, form, later, riskiest, Ask, Call, Dialog, Input, Pieces};
use super::live::{keeps_trying, listed_commands, shortened};
use super::{classify_cli_failure, AdapterError, AgentEvent, ProviderId};
use crate::agent_commands::remember;
use crate::mcp::{McpServerConfig, McpTransportKind};
use crate::providers::modes::Mode;
use crate::providers::{Acp, Provider};
use crate::tools::is_run_cancelled;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const INITIALIZE: u64 = 1;
const SESSION: u64 = 2;
const MODEL: u64 = 3;
const OPTION: u64 = 4;
const PROMPT: u64 = 5;
/// What the user wrote while the agent was working.
const ADDED: u64 = 6;

/// How often a turn goes on after a call that may not run.
const MAX_REFUSALS: usize = 10;

pub(super) struct Turn {
    provider: &'static Provider,
    acp: &'static Acp,
    cwd: PathBuf,
    ask: Ask,
    pub resume: Option<String>,
    /// Goes in front of the first prompt of a session.
    pub instructions: Option<String>,
    pub servers: BTreeMap<String, McpServerConfig>,
    state: State,
}

#[derive(Default)]
struct State {
    input: Option<Input>,
    session: Option<String>,
    /// What is left to choose before the prompt, by the category of the CLI's option.
    choices: VecDeque<(&'static str, String)>,
    /// Calls that have started: the name, and whether the chat shows it already.
    calls: HashMap<String, (String, bool)>,
    pieces: Pieces,
    /// The prompt is on its way. What comes earlier belongs to older turns.
    asked: bool,
    /// Tokens of the turn that an event has reported.
    counted: Tokens,
    context: u64,
    /// The models, efforts and modes that the CLI listed last.
    offered: Value,
    /// The lines of a turn that the CLI began by itself, when something in the background ended.
    by_itself: Vec<String>,
    /// The present turn is such a one.
    unasked: bool,
    /// The CLI takes another message while it works.
    steers: bool,
    /// What the user wrote during the turn of a CLI that does not. Its turn is stopped after the
    /// present step, and goes on with this.
    said: Vec<String>,
    stopping: bool,
    /// What the user wrote during the turn, until the CLI says that it took it.
    added: VecDeque<String>,
    /// Why the last call may not run. OpenCode ends its turn after a no.
    refused: Option<String>,
    refusals: usize,
    /// The CLI cannot resume a session, only load it.
    loads: bool,
    /// Where agy keeps what its tools gave.
    log: Option<AgyLog>,
}

#[derive(Default, Clone, Copy)]
struct Tokens {
    input: u64,
    output: u64,
    read: u64,
    written: u64,
}

impl Tokens {
    fn of(usage: &Value) -> Self {
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        Self {
            input: count("inputTokens"),
            output: count("outputTokens") + count("thoughtTokens"),
            read: count("cachedReadTokens"),
            written: count("cachedWriteTokens"),
        }
    }

    fn since(self, before: Self) -> Self {
        Self {
            input: self.input.saturating_sub(before.input),
            output: self.output.saturating_sub(before.output),
            read: self.read.saturating_sub(before.read),
            written: self.written.saturating_sub(before.written),
        }
    }

    fn event(self, cumulative: bool) -> Option<AgentEvent> {
        (self.input + self.output + self.read + self.written > 0).then_some(AgentEvent::Usage {
            input_tokens: self.input,
            output_tokens: self.output,
            cache_read_tokens: self.read,
            cache_write_tokens: self.written,
            cumulative,
        })
    }
}

impl Turn {
    pub(super) fn new(
        provider: &'static Provider,
        acp: &'static Acp,
        cwd: PathBuf,
        ask: Ask,
    ) -> Self {
        Self {
            provider,
            acp,
            cwd,
            ask,
            resume: None,
            instructions: None,
            servers: BTreeMap::new(),
            state: State::default(),
        }
    }

    fn failure(&self, message: &str) -> AdapterError {
        classify_cli_failure(self.provider.id.name(), None, message, None)
    }

    fn send(&mut self, message: Value) -> Result<(), AdapterError> {
        if let Some(input) = &mut self.state.input {
            input.send(&message);
        }
        Ok(())
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Result<(), AdapterError> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
    }

    fn listed_servers(&self) -> Vec<Value> {
        self.servers.iter().filter_map(server).collect()
    }

    fn open_session(&mut self) -> Result<(), AdapterError> {
        let mut params = json!({"cwd":self.cwd,"mcpServers":self.listed_servers()});
        let method = match &self.resume {
            Some(id) => {
                params["sessionId"] = json!(id);
                "session/resume"
            }
            None => "session/new",
        };
        self.request(SESSION, method, params)
    }

    /// Lists what this message wants to be different from what the CLI has.
    fn choose(&mut self) {
        let mode = self.mode_id();
        let wanted = [
            ("model", self.ask.model.clone()),
            ("thought_level", self.ask.effort.clone()),
            ("mode", mode),
        ];
        self.state.choices = wanted
            .into_iter()
            .filter_map(|(category, value)| Some((category, value?)))
            .collect();
    }

    /// Asks for the next choice that the CLI offers and does not have yet, and then for the turn.
    /// `offered` is what it listed last: the efforts depend on the model.
    fn next(&mut self, offered: &Value) -> Result<(), AdapterError> {
        let session = self.state.session.clone();
        while let Some((category, value)) = self.state.choices.pop_front() {
            let listed = |list: &Value, key: &str| {
                let entries = list.as_array().into_iter().flatten();
                // Options can be in groups.
                entries
                    .flat_map(|e| {
                        std::iter::once(e).chain(e["options"].as_array().into_iter().flatten())
                    })
                    .any(|entry| entry[key] == value.as_str())
            };
            if category == "model" && listed(&offered["models"]["availableModels"], "modelId") {
                let params = json!({"sessionId":session,"modelId":value});
                return self.request(MODEL, "session/set_model", params);
            }
            let options = offered["configOptions"].as_array();
            let option = options
                .into_iter()
                .flatten()
                .find(|option| option["category"] == category);
            let Some(option) = option else {
                let modes = &offered["modes"];
                let other = modes["currentModeId"] != value.as_str();
                if category == "mode" && other && listed(&modes["availableModes"], "id") {
                    let params = json!({"sessionId":session,"modeId":value});
                    return self.request(OPTION, "session/set_mode", params);
                }
                continue;
            };
            if option["currentValue"] == value.as_str() {
                continue;
            }
            if category == "model" || listed(&option["options"], "value") {
                let id = if category == "model" { MODEL } else { OPTION };
                let params = json!({"sessionId":session,"configId":option["id"],"value":value});
                return self.request(id, "session/set_config_option", params);
            }
        }
        self.send_prompt()
    }

    /// The name of the wanted mode, or of any that lets the agent work when it is still in the one
    /// for reading.
    fn mode_id(&self) -> Option<String> {
        let name = |mode| self.acp.modes.iter().find(|(m, _)| *m == mode);
        if let Some((_, name)) = name(self.ask.mode) {
            return Some((*name).to_owned());
        }
        let (_, reading) = name(Mode::Plan)?;
        let offered = &self.state.offered;
        let now = current(offered, "mode")?;
        let modes = offers(offered, "mode");
        let other = modes.into_iter().find(|id| id != reading)?;
        (now == *reading).then_some(other)
    }

    fn remember_commands(&self, listed: &[Value]) {
        let id = self.provider.id;
        // OpenCode lists its commands up to `compact`, and then its skills. It says that a command
        // is done when it has only begun, and never shows the answer.
        let commands = listed.iter().position(|one| one["name"] == "compact");
        let first = match commands {
            Some(at) if id == ProviderId::OPENCODE => at,
            None if id == ProviderId::OPENCODE => listed.len(),
            _ => 0,
        };
        remember(id, listed_commands(&listed[first..]));
    }

    fn send_prompt(&mut self) -> Result<(), AdapterError> {
        let instructions = self.instructions.take().filter(|_| self.resume.is_none());
        let mut prompt = match instructions {
            // OpenCode knows a command only at the beginning of what is not for the model alone.
            Some(instructions) if self.ask.command.is_some() => vec![
                json!({"type":"text","text":instructions,"annotations":{"audience":["assistant"]}}),
                json!({"type":"text","text":self.ask.prompt}),
            ],
            Some(instructions) => {
                let text = format!("{instructions}\n\n{}", self.ask.prompt);
                vec![json!({"type":"text","text":text})]
            }
            None => vec![json!({"type":"text","text":self.ask.prompt})],
        };
        for (kind, path) in &self.ask.pictures {
            if let Some(data) = as_base64(path) {
                prompt.push(json!({"type":"image","mimeType":kind,"data":data}));
            }
        }
        self.prompt(prompt)
    }

    fn prompt(&mut self, prompt: Vec<Value>) -> Result<(), AdapterError> {
        self.state.asked = true;
        self.request(
            PROMPT,
            "session/prompt",
            json!({"sessionId":self.state.session,"prompt":prompt}),
        )
    }

    fn response(
        &mut self,
        message: &Value,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, AdapterError> {
        let id = message["id"].as_u64();
        if id == Some(ADDED) {
            let text = self.state.added.pop_front();
            if let Some(text) = text.filter(|_| message["error"].is_object()) {
                later(&text);
            }
            return Ok(false);
        }
        if let Some(error) = message.get("error") {
            let text = error["data"]["details"]
                .as_str()
                .or_else(|| error["message"].as_str())
                .unwrap_or("the request failed");
            // An older CLI can only load a session, which repeats it first.
            if id == Some(SESSION) && error["code"] == -32601 && self.resume.is_some() {
                // One that can do neither starts anew.
                if std::mem::replace(&mut self.state.loads, true) {
                    self.resume = None;
                    let text = "[This agent cannot take up an earlier session, so it starts without what was said before.]\n".to_owned();
                    emit(AgentEvent::TextDelta { text });
                    self.open_session()?;
                    return Ok(false);
                }
                let servers = self.listed_servers();
                let params = json!({"cwd":self.cwd,"mcpServers":servers,"sessionId":self.resume});
                self.request(SESSION, "session/load", params)?;
                return Ok(false);
            }
            return Err(self.failure(text));
        }
        let result = &message["result"];
        match id {
            Some(INITIALIZE) => {
                self.state.steers = result["_meta"]["steering"]["supported"] == true;
                self.open_session()?;
            }
            Some(SESSION) => {
                let session = result["sessionId"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| self.resume.clone())
                    .ok_or_else(|| self.failure("the CLI named no session"))?;
                if self.provider.id == ProviderId::AGY {
                    self.state.log = AgyLog::of(&session);
                }
                self.state.session = Some(session.clone());
                self.state.offered = result.clone();
                self.choose();
                emit(AgentEvent::Started {
                    cli: self.provider.id,
                    model: self.ask.model.clone().or_else(|| current(result, "model")),
                    session_id: Some(session),
                });
                self.next(result)?;
            }
            Some(MODEL | OPTION) => {
                if result["configOptions"].is_array() {
                    self.state.offered["configOptions"] = result["configOptions"].clone();
                }
                let offered = self.state.offered.clone();
                self.next(&offered)?;
            }
            Some(PROMPT) => {
                self.state.pieces.flush(emit);
                self.count_the_rest(&result["usage"], emit);
                self.state.asked = false;
                let refused = self.state.refused.take();
                self.state.stopping = false;
                let said = std::mem::take(&mut self.state.said);
                if !said.is_empty() && !is_run_cancelled() {
                    self.state.counted = Tokens::default();
                    self.state.calls.clear();
                    // The next answer is a message of its own.
                    emit(AgentEvent::TextDelta {
                        text: "\n\n".to_owned(),
                    });
                    let text = format!(
                        "The user wrote while you were working:\n{}\n\nGo on with your work, with this in mind.",
                        said.join("\n\n")
                    );
                    self.prompt(vec![json!({"type":"text","text":text})])?;
                    return Ok(false);
                }
                return match (result["stopReason"].as_str(), refused) {
                    (Some("cancelled"), Some(why))
                        if !is_run_cancelled() && self.state.refusals < MAX_REFUSALS =>
                    {
                        self.state.refusals += 1;
                        self.state.counted = Tokens::default();
                        let text = format!(
                            "That call did not run: {why} Go on without it, or say what you need."
                        );
                        self.prompt(vec![json!({"type":"text","text":text})])?;
                        Ok(false)
                    }
                    (Some("cancelled"), _) => Err(AdapterError::Cancelled),
                    (Some("refusal"), _) => Err(self.failure("the model refused to answer")),
                    _ => {
                        self.subagents(true, emit);
                        emit(AgentEvent::Completed { summary: None });
                        Ok(true)
                    }
                };
            }
            _ => {}
        }
        Ok(false)
    }

    /// The end of a turn has its total. The last request filled the context, and the rest comes
    /// as a sum that says nothing about it.
    fn count_the_rest(&mut self, usage: &Value, emit: &mut dyn FnMut(AgentEvent)) {
        let left = Tokens::of(usage).since(self.state.counted);
        let last = Tokens {
            read: left.read.min(self.state.context),
            input: left.input.min(self.state.context.saturating_sub(left.read)),
            output: 0,
            written: 0,
        };
        let _ = left.since(last).event(true).map(&mut *emit);
        let _ = last.event(false).map(emit);
    }

    fn update(&mut self, update: &Value, emit: &mut dyn FnMut(AgentEvent)) {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.state
                        .pieces
                        .add(text, kind == "agent_thought_chunk", emit);
                }
            }
            "tool_call" | "tool_call_update" => {
                self.state.pieces.flush(emit);
                self.tool(update, emit);
            }
            "plan" => {
                self.state.pieces.flush(emit);
                let todos: Vec<Value> = update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| json!({"content":entry["content"],"status":entry["status"]}))
                    .collect();
                super::live::todo_list(todos, emit);
            }
            "session_info_update" => {
                let retry = &update["_meta"]["opencode/retry"];
                if keeps_the_user_waiting(retry) {
                    let error = &retry["error"];
                    let said = error["message"].as_str().unwrap_or_default();
                    let status = error["status"].as_u64();
                    self.state.pieces.flush(emit);
                    emit(keeps_trying(self.provider.name, status, said));
                }
                if update["_meta"]["opencode/compaction"]["status"] == "completed" {
                    self.state.pieces.flush(emit);
                    emit(shortened(self.provider.name));
                }
            }
            "usage_update" => {
                self.quiet(emit);
                self.subagents(false, emit);
                self.state.context = update["used"].as_u64().unwrap_or(0);
                let total = Tokens::of(&update["_meta"]["antigravity"]["turnUsage"]);
                let _ = total.since(self.state.counted).event(false).map(emit);
                if total.input + total.output > 0 {
                    self.state.counted = total;
                }
            }
            _ => {}
        }
    }

    fn tool(&mut self, update: &Value, emit: &mut dyn FnMut(AgentEvent)) {
        let Some(id) = update["toolCallId"].as_str() else {
            return;
        };
        let raw = &update["rawInput"];
        let through = raw["ToolName"]
            .as_str()
            .filter(|_| self.reaches_mcp(update));
        let entry = self.state.calls.entry(id.to_owned()).or_insert_with(|| {
            let name = ["name", "kind", "title"]
                .iter()
                .find_map(|key| update[*key].as_str());
            (through.or(name).unwrap_or("tool").to_owned(), false)
        });
        let status = update["status"].as_str().unwrap_or_default();
        let ended = matches!(status, "completed" | "failed");
        // The first message often comes before the CLI knows the input.
        if !entry.1 && (status != "pending" || ended) {
            entry.1 = true;
            emit(AgentEvent::ToolCall {
                name: entry.0.clone(),
                input: if through.is_some() {
                    raw["Arguments"].clone()
                } else {
                    raw.clone()
                },
            });
        }
        if ended {
            let name = entry.0.clone();
            self.state.calls.remove(id);
            let mut output = output(update);
            if let Some(log) = self.state.log.as_mut().filter(|_| output.is_empty()) {
                let tool = update["name"].as_str().unwrap_or(&name);
                match log.result(&name, tool, raw) {
                    Some(found) => output = found,
                    // In the chat the call goes on until its subagents answer.
                    None => return,
                }
            }
            emit(AgentEvent::ToolResult {
                name,
                output,
                is_error: status == "failed",
            });
        }
    }

    /// Shows what the subagents of agy answered since the last time.
    fn subagents(&mut self, at_the_end: bool, emit: &mut dyn FnMut(AgentEvent)) {
        let log = self.state.log.as_mut();
        for (name, output) in log.map_or_else(Vec::new, |log| log.answered(at_the_end)) {
            self.state.pieces.flush(emit);
            emit(AgentEvent::ToolResult {
                name,
                output,
                is_error: false,
            });
        }
    }

    /// agy reaches every MCP tool through one of its own.
    fn reaches_mcp(&self, tool: &Value) -> bool {
        self.provider.id == ProviderId::AGY
            && tool["kind"] != "execute"
            && tool["rawInput"]["ServerName"].is_string()
    }

    fn asks(
        &mut self,
        id: &Value,
        params: &Value,
        waiting: &AtomicBool,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.state.pieces.flush(emit);
        let tool = &params["toolCall"];
        let raw = &tool["rawInput"];
        // The model can add fields that the tool does not know.
        let command = ["command", "CommandLine", "cmd"]
            .iter()
            .find_map(|key| raw[*key].as_str())
            .filter(|_| tool["kind"] == "execute");
        let locations = tool["locations"].as_array().into_iter().flatten();
        let paths: Vec<&str> = locations.filter_map(|l| l["path"].as_str()).collect();
        let path = riskiest(&paths, &self.cwd);
        let title = tool["title"].as_str().unwrap_or("a tool");
        let (name, input) = match (tool["kind"].as_str(), command) {
            (_, Some(command)) => ("bash", json!({"command":command})),
            (Some("edit" | "delete" | "move"), _) => ("edit", json!({"path":path})),
            (Some("read"), _) => ("read", json!({"path":path})),
            (Some("search"), _) => ("grep", json!({"path":path})),
            (Some("fetch"), _) => ("web_fetch", json!({"url":raw["url"]})),
            _ => (
                tool["name"].as_str().unwrap_or("external_tool"),
                raw.clone(),
            ),
        };
        let call = Call {
            name,
            input,
            summary: format!("{name}: {title}"),
            shown: raw.clone(),
            judged: self.acp.judges && self.ask.mode == Mode::Auto,
        };
        // Dingo checks the calls of its own tools itself.
        let own = self.reaches_mcp(tool) && raw["ServerName"] == super::DELEGATE_SESSION_SERVER;
        let answer = if own {
            Ok(())
        } else {
            allowed(call, self.ask.mode, &self.cwd, waiting)
        };
        if is_run_cancelled() {
            return Err(AdapterError::Cancelled);
        }
        self.state.refused = answer.as_ref().err().cloned();
        let wanted = if answer.is_ok() {
            "allow_once"
        } else {
            "reject_once"
        };
        let options = params["options"].as_array().into_iter().flatten();
        let choice = options.clone().find(|o| o["kind"] == wanted).or_else(|| {
            let prefix = if answer.is_ok() { "allow" } else { "reject" };
            options
                .clone()
                .find(|o| o["kind"].as_str().is_some_and(|k| k.starts_with(prefix)))
        });
        let outcome = match choice {
            Some(option) => json!({"outcome":"selected","optionId":option["optionId"]}),
            None => json!({"outcome":"cancelled"}),
        };
        self.send(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
    }
}

/// Whether OpenCode was refused twice, or waits long after the first time. It mostly gets through
/// at once, and nobody has to know. `attempt` is the one to come.
fn keeps_the_user_waiting(retry: &Value) -> bool {
    const LONG_MS: i64 = 10_000;
    let soon = crate::clock::format_iso8601(crate::clock::now_ms() + LONG_MS, 0);
    let at = retry["nextRetryAt"].as_str().unwrap_or_default();
    // Both times are UTC, and the same up to the seconds when written.
    let waits_long = at.get(..19).is_some_and(|at| at > &soon[..19]);
    retry["attempt"].as_u64().is_some_and(|attempt| attempt > 2) || waits_long
}

/// The option of the session for this category, such as its model.
fn option<'a>(session: &'a Value, category: &str) -> Option<&'a Value> {
    let options = session["configOptions"].as_array()?;
    options.iter().find(|option| option["category"] == category)
}

fn current(session: &Value, category: &str) -> Option<String> {
    let chosen = match (option(session, category), category) {
        (Some(option), _) => &option["currentValue"],
        (None, "mode") => &session["modes"]["currentModeId"],
        (None, "model") => &session["models"]["currentModelId"],
        _ => return None,
    };
    chosen.as_str().map(str::to_owned)
}

/// The values that the session offers for this category.
fn offers(session: &Value, category: &str) -> Vec<String> {
    let (list, key) = match option(session, category) {
        Some(option) => (&option["options"], "value"),
        None => (&session["modes"]["availableModes"], "id"),
    };
    let entries = list.as_array().into_iter().flatten();
    entries
        .filter_map(|entry| entry[key].as_str().map(str::to_owned))
        .collect()
}

fn server((name, config): (&String, &McpServerConfig)) -> Option<Value> {
    let pairs = |map: &BTreeMap<String, String>| -> Vec<Value> {
        map.iter()
            .map(|(name, value)| json!({"name":name,"value":value}))
            .collect()
    };
    Some(match config.resolved_transport().ok()? {
        McpTransportKind::Stdio => json!({
            "name":name,"command":config.command,"args":config.args,"env":pairs(&config.env)
        }),
        McpTransportKind::Http => json!({
            "type":"http","name":name,"url":config.url,"headers":pairs(&config.headers)
        }),
        McpTransportKind::Sse => json!({
            "type":"sse","name":name,"url":config.url,"headers":pairs(&config.headers)
        }),
    })
}

fn output(update: &Value) -> String {
    let texts: Vec<&str> = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["content"]["text"].as_str())
        .collect();
    if !texts.is_empty() {
        return texts.join("\n");
    }
    let raw = &update["rawOutput"];
    raw.as_str()
        .or_else(|| raw["output"].as_str())
        .or_else(|| raw["error"].as_str())
        .unwrap_or_default()
        .to_owned()
}

impl Dialog for Turn {
    fn between(&mut self, line: String) {
        const WORKS: [&str; 3] = ["agent_message_chunk", "agent_thought_chunk", "tool_call"];
        let message: Value = serde_json::from_str(&line).unwrap_or_default();
        let params = &message["params"];
        let ours = params["sessionId"].as_str() == self.state.session.as_deref();
        let kind = params["update"]["sessionUpdate"].as_str();
        let asks = message["id"].is_number() || message["id"].is_string();
        if ours
            && (asks || kind.is_some_and(|kind| WORKS.contains(&kind)) || self.began_by_itself())
        {
            self.state.by_itself.push(line);
        }
    }

    fn began_by_itself(&self) -> bool {
        !self.state.by_itself.is_empty()
    }

    fn waiting_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.state.by_itself)
    }

    fn ends_with_silence(&self) -> Option<Duration> {
        self.state.unasked.then_some(Duration::from_secs(5))
    }

    fn ask(&mut self, ask: Ask) {
        let prompt = message_beside(&ask.prompt);
        self.state.unasked = prompt.is_none() && self.began_by_itself();
        self.state.refused = None;
        self.state.refusals = 0;
        self.state.said.clear();
        self.state.stopping = false;
        if self.state.unasked {
            self.state.asked = true;
            return;
        }
        let prompt = prompt.unwrap_or_else(|| WORK_IS_GONE.to_owned());
        self.ask = Ask { prompt, ..ask };
        if self.state.session.is_some() {
            self.state.counted = Tokens::default();
            self.state.calls.clear();
            if let Some(log) = &mut self.state.log {
                log.forget();
            }
            // The session has the instructions.
            self.instructions = None;
            self.choose();
            let offered = self.state.offered.clone();
            let _ = self.next(&offered);
        }
    }

    fn add(&mut self, text: &str) -> bool {
        let can = self.state.asked && !self.state.unasked;
        if can && !self.state.steers {
            self.state.said.push(text.to_owned());
        } else if can {
            let prompt = json!([{"type":"text","text":text}]);
            let params = json!({"sessionId":self.state.session,"prompt":prompt});
            let _ = self.request(ADDED, "_session/steering", params);
            self.state.added.push_back(text.to_owned());
        }
        can
    }

    fn quiet(&mut self, emit: &mut dyn FnMut(AgentEvent)) {
        let news = self.state.log.as_mut().map(AgyLog::news);
        for event in news.into_iter().flatten() {
            self.state.pieces.flush(emit);
            emit(event);
        }
    }

    fn session(&self) -> Option<&str> {
        self.state.session.as_deref()
    }

    fn close(&mut self) {
        self.state.input = None;
    }

    fn open(&mut self, input: Input) -> Result<(), AdapterError> {
        self.state.input = Some(input);
        self.request(
            INITIALIZE,
            "initialize",
            json!({
                "protocolVersion":1,
                "clientInfo":{"name":"dingo","title":"Dingo","version":env!("CARGO_PKG_VERSION")},
                "clientCapabilities":{"elicitation":{"form":{}}}
            }),
        )
    }

    fn receive(
        &mut self,
        line: &str,
        waiting: &AtomicBool,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, AdapterError> {
        // Some versions write a notice to stdout as well.
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        let params = &message["params"];
        match (message["method"].as_str(), message.get("id")) {
            (None, _) => return self.response(&message, emit),
            (Some("session/update"), None) => {
                let ours = params["sessionId"].as_str() == self.state.session.as_deref();
                if let Some(listed) = params["update"]["availableCommands"].as_array() {
                    self.remember_commands(listed);
                }
                if self.state.asked && ours {
                    self.update(&params["update"], emit);
                    let step_ended = matches!(
                        params["update"]["status"].as_str(),
                        Some("completed" | "failed")
                    ) && self.state.calls.is_empty();
                    let waits = !self.state.said.is_empty() && !self.state.stopping;
                    if step_ended && waits {
                        self.state.stopping = true;
                        let params = json!({"sessionId":self.state.session});
                        self.send(
                            json!({"jsonrpc":"2.0","method":"session/cancel","params":params}),
                        )?;
                    }
                }
            }
            (Some("session/request_permission"), Some(id)) => {
                self.asks(id, params, waiting, emit)?;
            }
            (Some("elicitation/create" | "session/elicitation"), Some(id)) => {
                let result = form(params, waiting);
                if is_run_cancelled() {
                    return Err(AdapterError::Cancelled);
                }
                self.send(json!({"jsonrpc":"2.0","id":id,"result":result}))?;
            }
            (Some(_), Some(id)) => self.send(json!({
                "jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}
            }))?,
            (Some(_), None) => {}
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_wait_for_the_service_is_not_worth_a_word() {
        let at = |ms: i64| {
            let time = crate::clock::format_iso8601(crate::clock::now_ms() + ms, 0);
            time.replace("+00:00", ".173Z")
        };
        let waits = |attempt: u64, ms: i64| {
            keeps_the_user_waiting(&json!({"attempt":attempt,"nextRetryAt":at(ms)}))
        };
        assert!(!waits(2, 2_000));
        assert!(waits(2, 60_000));
        assert!(waits(3, 2_000));
        assert!(!keeps_the_user_waiting(&Value::Null));
    }

    #[test]
    fn what_opencode_says_beside_the_answer_is_a_notice() {
        let provider = ProviderId::OPENCODE.provider();
        let program = provider.program().expect("OpenCode is a program");
        let crate::providers::Protocol::Acp(acp) = &program.speaks else {
            panic!("OpenCode speaks ACP");
        };
        let ask = Ask {
            prompt: String::new(),
            pictures: Vec::new(),
            mode: Mode::Auto,
            model: None,
            effort: None,
            command: None,
        };
        let mut turn = Turn::new(provider, acp, PathBuf::new(), ask);
        let mut said = |meta: Value| {
            let mut texts = Vec::new();
            let update = json!({"sessionUpdate":"session_info_update","_meta":meta});
            turn.update(&update, &mut |event| match event {
                AgentEvent::Notice { text, again: true } => texts.push(text),
                other => panic!("{other:?}"),
            });
            texts.join("|")
        };
        let error = json!({"type":"provider.internal","message":"Slow down","status":429});
        assert_eq!(
            said(json!({"opencode/retry":{"attempt":3,"error":error}})),
            "The service of OpenCode takes no more requests for the moment. OpenCode keeps trying, and goes on by itself."
        );
        assert_eq!(said(json!({"opencode/retry":null})), "");
        assert_eq!(
            said(json!({"opencode/compaction":{"status":"started"}})),
            ""
        );
        assert!(said(json!({"opencode/compaction":{"status":"completed"}})).contains("shortened"));
    }
}
