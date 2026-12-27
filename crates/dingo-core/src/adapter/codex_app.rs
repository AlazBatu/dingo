//! One stdio app-server per writable daemon turn. Codex owns command execution.
use super::live::{
    allowed, answers, later, listed_commands, riskiest, Ask, Call, Dialog, Input, Pieces,
    STILL_WORKS,
};
use super::{classify_cli_failure, codex_items, AdapterError, AgentEvent, ProviderId};
use crate::agent_commands::{remember, AgentCommand};
use crate::permissions::unwrap_shell;
use crate::providers::modes::Mode;
use crate::tools::is_run_cancelled;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// What the chat calls the start of a subagent.
const SPAWN: &str = "spawn_agent";
/// The id of the request for the skills. The turn does not wait for the answer.
const SKILLS: u64 = 5;

/// Codex has this in its own terminal, and takes it as a request of its own.
fn review() -> AgentCommand {
    AgentCommand {
        name: "review".to_owned(),
        description: "Review the uncommitted changes, or what you name".to_owned(),
        path: None,
    }
}

pub(super) struct Turn {
    stdin: Option<Input>,
    cwd: PathBuf,
    /// Codex keeps these with the thread, also when it compacts it.
    instructions: Option<String>,
    ask: Ask,
    resume: Option<String>,
    thread: Option<String>,
    turn: Option<String>,
    commands: HashMap<String, Value>,
    /// The steps whose start is in the chat.
    shown: HashSet<String>,
    /// How often Codex tried its service again in this turn.
    retries: usize,
    /// When the subscription works again, while it is used up.
    limit_resets_at: Option<i64>,
    /// Codex's own subagents by their threads, and what came of those that are done.
    subagents: VecDeque<(String, Option<(String, bool)>)>,
    /// The last thing that each of them said.
    answers: HashMap<String, String>,
    pieces: Pieces,
    /// The message that has reached the chat piece by piece already.
    streamed: Option<String>,
    /// Codex was started with the profile of Dingo and has to use it.
    profile: bool,
    /// What the user wrote during the turn, until Codex says that it took it.
    added: VecDeque<String>,
}

impl Turn {
    pub(super) fn new(
        cwd: &Path,
        resume: Option<&str>,
        instructions: Option<&str>,
        ask: Ask,
    ) -> Self {
        Self {
            stdin: None,
            cwd: cwd.into(),
            instructions: instructions.map(str::to_owned),
            profile: ask.mode != Mode::Full && crate::sandbox::needs_database_guard(),
            ask,
            resume: resume
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            thread: None,
            turn: None,
            commands: HashMap::new(),
            shown: HashSet::new(),
            answers: HashMap::new(),
            retries: 0,
            limit_resets_at: None,
            subagents: VecDeque::new(),
            pieces: Pieces::default(),
            streamed: None,
            added: VecDeque::new(),
        }
    }

    fn policy(&self) -> &'static str {
        if self.ask.mode == Mode::Full {
            "never"
        } else {
            "on-request"
        }
    }

    fn watchdog(&self) -> &'static str {
        if self.ask.mode == Mode::Auto {
            "auto_review"
        } else {
            "user"
        }
    }

    fn begin_turn(&mut self) -> Result<(), AdapterError> {
        let mut input = vec![json!({"type":"text","text":self.ask.prompt})];
        match &self.ask.command {
            Some((AgentCommand { name, path, .. }, _)) if path.is_some() => {
                input.insert(0, json!({"type":"skill","name":name,"path":path}));
            }
            Some((_, wish)) => {
                let target = if wish.is_empty() {
                    json!({"type":"uncommittedChanges"})
                } else {
                    json!({"type":"custom","instructions":wish})
                };
                let params = json!({"threadId":self.thread,"delivery":"inline","target":target});
                return self.send(json!({"id":3,"method":"review/start","params":params}));
            }
            None => {}
        }
        for (_, path) in &self.ask.pictures {
            input.push(json!({"type":"localImage","path":path}));
        }
        self.send(json!({"id":3,"method":"turn/start","params":{
            "threadId":self.thread,"cwd":self.cwd,"approvalPolicy":self.policy(),
            "approvalsReviewer":self.watchdog(),
            "model":self.ask.model,"effort":self.ask.effort,"input":input
        }}))
    }

    fn send(&mut self, msg: Value) -> Result<(), AdapterError> {
        if let Some(stdin) = &mut self.stdin {
            stdin.send(&msg);
        }
        Ok(())
    }

    fn response(
        &mut self,
        msg: &Value,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        // An answer to what the user added.
        if msg["id"] == 4 {
            if let Some(text) = self.added.pop_front().filter(|_| msg["error"].is_object()) {
                later(&text);
            }
            return Ok(());
        }
        if msg["id"] == SKILLS {
            let folders = msg["result"]["data"].as_array().into_iter().flatten();
            let skills = folders.filter_map(|folder| folder["skills"].as_array());
            let skills = skills.flatten().filter(|skill| skill["enabled"] != false);
            let mut commands = vec![review()];
            commands.extend(listed_commands(skills));
            if msg["error"].is_null() {
                remember(ProviderId::CODEX, commands);
            }
            return Ok(());
        }
        if let Some(err) = msg["error"]["message"].as_str() {
            return Err(failure(err));
        }
        let result = &msg["result"];
        match msg["id"].as_u64() {
            Some(1) => {
                self.send(json!({"method":"initialized","params":{}}))?;
                let sandbox = match self.ask.mode {
                    Mode::Plan | Mode::Ask => "read-only",
                    Mode::Edits | Mode::Auto => "workspace-write",
                    Mode::Full => "danger-full-access",
                };
                let mut params = json!({"cwd":self.cwd,
                    "approvalPolicy":self.policy(),"approvalsReviewer":self.watchdog(),"model":self.ask.model,
                    "developerInstructions":self.instructions});
                // This older setting would replace the profile.
                if !self.profile {
                    params["sandbox"] = json!(sandbox);
                }
                let method = if let Some(id) = &self.resume {
                    params["threadId"] = json!(id);
                    "thread/resume"
                } else {
                    "thread/start"
                };
                self.send(json!({"id":2,"method":method,"params":params}))
            }
            Some(2) => {
                let thread = result["thread"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| failure("Missing Codex thread id"))?;
                if self.profile
                    && result["activePermissionProfile"]["id"] != crate::sandbox::CODEX_PROFILE
                {
                    return Err(failure(OLD_CODEX));
                }
                self.thread = Some(thread.into());
                emit(AgentEvent::Started {
                    cli: ProviderId::CODEX,
                    model: result["model"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| self.ask.model.clone()),
                    session_id: self.thread.clone(),
                });
                self.begin_turn()
            }
            Some(3) => {
                let id = result["turn"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| failure("Missing Codex turn id"))?;
                self.turn = Some(id.into());
                let params = json!({"cwds":[self.cwd]});
                self.send(json!({"id":SKILLS,"method":"skills/list","params":params}))
            }
            _ => Err(failure("Unexpected Codex response id")),
        }
    }

    /// Codex tells of its own subagents in their life, not as one call.
    fn subagent(&mut self, item: &Value, emit: &mut dyn FnMut(AgentEvent)) {
        let thread = item["agentThreadId"].as_str().unwrap_or_default();
        let kind = item["kind"].as_str().unwrap_or_default();
        match kind {
            "started" => {
                self.subagents.push_back((thread.to_owned(), None));
                emit(AgentEvent::ToolCall {
                    name: SPAWN.to_owned(),
                    input: json!({"agent":item["agentPath"],"model":item["model"]}),
                });
            }
            "completed" | "interrupted" => {
                let answer = self.answers.remove(thread).unwrap_or_default();
                let mut open = self.subagents.iter_mut();
                if let Some((_, result)) = open.find(|(id, done)| id == thread && done.is_none()) {
                    *result = Some((answer, kind == "interrupted"));
                }
                self.show_subagents(false, emit);
            }
            _ => {}
        }
    }

    /// The chat gives a result to the oldest open call of its tool, so they come in that order.
    fn show_subagents(&mut self, at_the_end: bool, emit: &mut dyn FnMut(AgentEvent)) {
        while self
            .subagents
            .front()
            .is_some_and(|(_, done)| at_the_end || done.is_some())
        {
            let done = self.subagents.pop_front().and_then(|(_, done)| done);
            let (output, is_error) = done.unwrap_or_else(|| (STILL_WORKS.to_owned(), false));
            emit(AgentEvent::ToolResult {
                name: SPAWN.to_owned(),
                output,
                is_error,
            });
        }
    }
}

impl Dialog for Turn {
    fn ask(&mut self, ask: Ask) {
        self.ask = ask;
        if self.thread.is_some() {
            self.turn = None;
            self.commands.clear();
            self.shown.clear();
            self.subagents.clear();
            self.retries = 0;
            let _ = self.begin_turn();
        }
    }

    fn add(&mut self, text: &str) -> bool {
        let Some(turn) = &self.turn else {
            return false;
        };
        let _ = self.send(json!({"id":4,"method":"turn/steer","params":{
            "threadId":self.thread,"expectedTurnId":turn,
            "input":[{"type":"text","text":text}]
        }}));
        self.added.push_back(text.to_owned());
        true
    }

    fn session(&self) -> Option<&str> {
        self.thread.as_deref()
    }

    fn close(&mut self) {
        self.stdin = None;
    }

    fn open(&mut self, stdin: Input) -> Result<(), AdapterError> {
        self.stdin = Some(stdin);
        self.send(json!({"id":1,"method":"initialize","params":{
            "clientInfo":{"name":"dingo","title":"Dingo","version":env!("CARGO_PKG_VERSION")},
            // Or Codex leaves out which limits a command asks to lift.
            "capabilities":{"experimentalApi":true}
        }}))
    }

    fn receive(
        &mut self,
        line: &str,
        waiting: &AtomicBool,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, AdapterError> {
        let msg: Value = serde_json::from_str(line)
            .map_err(|e| failure(&format!("Invalid Codex JSON-RPC: {e}")))?;
        let Some(method) = msg["method"].as_str() else {
            self.response(&msg, emit)?;
            return Ok(false);
        };
        let p = &msg["params"];
        let same_thread = self.thread.is_some() && p["threadId"].as_str() == self.thread.as_deref();
        let same_turn =
            same_thread && self.turn.is_some() && p["turnId"].as_str() == self.turn.as_deref();
        if let Some(id) = msg.get("id") {
            // Codex's own subagents have threads of their own in this process.
            let ours = same_turn || (!same_thread && self.turn.is_some());
            let result = match method {
                _ if !ours && method.starts_with("item/") => json!({"decision":"decline"}),
                "item/commandExecution/requestApproval" => {
                    let item = p["itemId"].as_str().and_then(|id| self.commands.get(id));
                    let yes = self.approve_command(p, item, waiting);
                    json!({"decision":if yes {"accept"} else {"decline"}})
                }
                "item/fileChange/requestApproval" => {
                    let item = p["itemId"].as_str().and_then(|id| self.commands.get(id));
                    let yes = self.approve_edit(p, item, waiting);
                    json!({"decision":if yes {"accept"} else {"decline"}})
                }
                "item/permissions/requestApproval" => {
                    let wants = &p["permissions"];
                    let summary = match (&wants["network"]["enabled"], &wants["fileSystem"]) {
                        (Value::Bool(true), Value::Null) => {
                            "Let Codex use the network in this turn?"
                        }
                        (Value::Bool(true), _) => {
                            "Let Codex use the network and more folders in this turn?"
                        }
                        _ => "Let Codex use more folders in this turn?",
                    };
                    let call = Call {
                        name: "codex_permissions",
                        input: wants.clone(),
                        summary: summary.to_owned(),
                        shown: json!({"reason":p["reason"],"additionalPermissions":wants}),
                        judged: true,
                    };
                    let yes = allowed(call, self.ask.mode, &self.cwd, waiting).is_ok();
                    json!({"permissions":if yes {wants.clone()} else {json!({})},"scope":"turn"})
                }
                "item/tool/requestUserInput" => {
                    let said = answers(&p["questions"], waiting).unwrap_or_default();
                    let answers: serde_json::Map<String, Value> = p["questions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|q| {
                            let answer = said[q["question"].as_str()?].as_str()?;
                            Some((q["id"].as_str()?.to_owned(), json!({"answers":[answer]})))
                        })
                        .collect();
                    json!({"answers":answers})
                }
                "mcpServer/elicitation/request" if !p["_meta"]["codex_approval_kind"].is_null() => {
                    let action = if self.approve_tool(p, waiting) {
                        "accept"
                    } else {
                        "decline"
                    };
                    json!({"action":action,"content":{}})
                }
                "mcpServer/elicitation/request" => super::live::form(p, waiting),
                _ => {
                    self.send(json!({"id":id,"error":{"code":-32601,"message":"Unsupported Codex request"}}))?;
                    return Ok(false);
                }
            };
            if is_run_cancelled() {
                return Err(AdapterError::Cancelled);
            }
            self.send(json!({"id":id,"result":result}))?;
            return Ok(false);
        }

        match method {
            "item/started" if same_turn => {
                let item = &p["item"];
                let id = item["id"].as_str().unwrap_or_default();
                let kind = codex_items::kind(item);
                if matches!(kind.as_str(), "command_execution" | "file_change") {
                    self.commands.insert(id.to_owned(), item.clone());
                }
                // The user sees a step while it runs. What a search looks for comes at its end.
                if let Some((name, input)) =
                    codex_items::call(item).filter(|_| kind != "web_search")
                {
                    self.pieces.flush(emit);
                    self.shown.insert(id.to_owned());
                    emit(AgentEvent::ToolCall { name, input });
                }
            }
            "item/agentMessage/delta" if same_turn => {
                if let (Some(text), Some(id)) = (p["delta"].as_str(), p["itemId"].as_str()) {
                    self.streamed = Some(id.to_owned());
                    self.pieces.add(text, false, emit);
                }
            }
            "item/completed" if same_turn => {
                let item = &p["item"];
                let id = item["id"].as_str().unwrap_or_default();
                self.pieces.flush(emit);
                self.commands.remove(id);
                let shown = self.shown.remove(id);
                let streamed = self.streamed.take().is_some_and(|streamed| streamed == id);
                if codex_items::kind(item) == "sub_agent_activity" {
                    self.subagent(item, emit);
                }
                codex_items::finished(item, &mut |event| match event {
                    AgentEvent::ToolCall { .. } if shown => {}
                    AgentEvent::TextDelta { .. } if streamed => {}
                    event => emit(event),
                });
            }
            "item/completed" if !same_thread && p["item"]["type"] == "agentMessage" => {
                if let (Some(thread), Some(text)) =
                    (p["threadId"].as_str(), p["item"]["text"].as_str())
                {
                    self.answers.insert(thread.to_owned(), text.to_owned());
                }
            }
            // Codex tries again by itself. The first time is often enough.
            "error" if same_turn && p["willRetry"] == true => {
                self.retries += 1;
                if self.retries == 2 {
                    let text =
                        "Codex cannot reach its service. It keeps trying, and goes on by itself.";
                    emit(AgentEvent::Notice {
                        text: text.to_owned(),
                        again: true,
                    });
                }
            }
            "warning" | "guardianWarning" if same_thread || p["threadId"].is_null() => {
                if let Some(text) = p["message"].as_str() {
                    self.pieces.flush(emit);
                    emit(AgentEvent::Notice {
                        text: text.to_owned(),
                        again: false,
                    });
                }
            }
            "model/rerouted" if same_turn => {
                if let (Some(from), Some(to)) = (p["fromModel"].as_str(), p["toModel"].as_str()) {
                    emit(AgentEvent::Notice {
                        text: format!("Codex answers with {to} instead of {from}."),
                        again: true,
                    });
                }
            }
            "turn/plan/updated" if same_turn => {
                self.pieces.flush(emit);
                codex_items::plan(&p["plan"], emit);
            }
            "thread/tokenUsage/updated" if same_turn => {
                let usage = &p["tokenUsage"]["last"];
                let cached = usage["cachedInputTokens"].as_u64().unwrap_or(0);
                emit(AgentEvent::Usage {
                    input_tokens: usage["inputTokens"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_sub(cached),
                    output_tokens: usage["outputTokens"].as_u64().unwrap_or(0),
                    cache_read_tokens: cached,
                    cache_write_tokens: 0,
                    cumulative: false,
                });
            }
            "account/rateLimits/updated" => {
                self.limit_resets_at = super::limits::of_codex(&p["rateLimits"]);
            }
            "turn/completed"
                if same_thread
                    && self.turn.is_some()
                    && p["turn"]["id"].as_str() == self.turn.as_deref() =>
            {
                match p["turn"]["status"].as_str() {
                    Some("completed") => {
                        self.show_subagents(true, emit);
                        emit(AgentEvent::Completed { summary: None });
                    }
                    Some("interrupted") => return Err(AdapterError::Cancelled),
                    _ => {
                        let error = &p["turn"]["error"];
                        let message = error["message"].as_str().unwrap_or("Codex turn failed");
                        let resets_at = self
                            .limit_resets_at
                            .filter(|_| error["codexErrorInfo"] == "usageLimitExceeded");
                        return Err(super::limits::used_up(resets_at, message)
                            .unwrap_or_else(|| failure(message)));
                    }
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

/// An older Codex skips settings it does not know, and would run without the protection.
pub(super) const OLD_CODEX: &str = "This version of Codex cannot keep its commands away from Dingo's database. Update it with: npm install -g @openai/codex@latest";

fn failure(message: &str) -> AdapterError {
    classify_cli_failure("codex app-server", None, message, None)
}

impl Turn {
    fn approve_command(&self, params: &Value, item: Option<&Value>, waiting: &AtomicBool) -> bool {
        // A turn that may only read runs what it needs in its sandbox.
        if self.ask.mode == Mode::Plan {
            return false;
        }
        // Never grant a session, prefix, or persistent network rule.
        if let Some(choices) = params["availableDecisions"].as_array() {
            if !choices.iter().any(|v| v == "accept") {
                return false;
            }
        }
        // Codex can omit command and cwd when it has already sent item/started.
        let field = |key: &str| {
            params[key]
                .as_str()
                .or_else(|| item.and_then(|i| i[key].as_str()))
        };
        let command = field("command")
            .filter(|s| !s.trim().is_empty())
            .map(unwrap_shell);
        let command = command.as_deref();
        let network = &params["networkApprovalContext"];
        let host = network["host"].as_str().filter(|s| !s.trim().is_empty());
        if command.is_none() && host.is_none() {
            return false;
        }
        // Outside the sandbox nothing else keeps a command from the database.
        if command.is_some_and(|command| command.contains("state.db")) {
            return false;
        }
        let cwd = field("cwd").map_or(self.cwd.as_path(), Path::new);
        let mut shown = json!({"command":command,"cwd":cwd});
        for key in ["reason", "networkApprovalContext", "additionalPermissions"] {
            if !params[key].is_null() {
                shown[key] = params[key].clone();
            }
        }
        let summary = if host.is_some() {
            "Allow this Codex network request?"
        } else if params["additionalPermissions"]["network"]["enabled"] == true {
            "Allow this Codex command to use the network once?"
        } else {
            "Allow this Codex command outside its sandbox once?"
        };
        let call = Call {
            name: "bash",
            input: json!({"command":command,"path":cwd}),
            summary: summary.to_owned(),
            shown,
            // Codex runs what is harmless in its sandbox. What it asks about needs the user.
            judged: true,
        };
        allowed(call, self.ask.mode, &self.cwd, waiting).is_ok()
    }

    /// A tool of an MCP server that Codex does not run without a yes.
    fn approve_tool(&self, params: &Value, waiting: &AtomicBool) -> bool {
        let meta = &params["_meta"];
        let message = params["message"].as_str().unwrap_or("Use an MCP tool?");
        let call = Call {
            name: "mcp_call_tool",
            input: json!({"server":params["serverName"],"arguments":meta["tool_params"]}),
            summary: message.to_owned(),
            shown: json!({"server":params["serverName"],"arguments":meta["tool_params"]}),
            judged: true,
        };
        allowed(call, self.ask.mode, &self.cwd, waiting).is_ok()
    }

    fn approve_edit(&self, params: &Value, item: Option<&Value>, waiting: &AtomicBool) -> bool {
        let changes = item.map(|item| &item["changes"]);
        let paths: Vec<&str> = changes
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|change| change["path"].as_str())
            .collect();
        let Some(path) = riskiest(&paths, &self.cwd) else {
            return false;
        };
        let call = Call {
            name: "edit",
            input: json!({"path":path}),
            summary: format!("edit: {}", paths.join(", ")),
            shown: json!({"path":paths.join(", "),"reason":params["reason"]}),
            judged: true,
        };
        allowed(call, self.ask.mode, &self.cwd, waiting).is_ok()
    }
}
