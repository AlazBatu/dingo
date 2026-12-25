//! One stdio app-server per writable daemon turn. Codex owns command execution.
use super::{classify_cli_failure, AdapterError, AgentEvent, CliKind, CodexAdapter};
use crate::permissions::{
    evaluate_permission_in_workspace, unwrap_shell, ApprovalRequest, PermissionDecision,
    PermissionMode,
};
use crate::security::redact_secrets;
use crate::tools::{current_run_context, is_run_cancelled};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Turn {
    stdin: Option<ChildStdin>,
    cwd: PathBuf,
    /// Codex keeps these with the thread, also when it compacts it.
    instructions: Option<String>,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    resume: Option<String>,
    thread: Option<String>,
    turn: Option<String>,
    commands: HashMap<String, Value>,
    /// Codex was started with the profile of Dingo and has to use it.
    profile: bool,
}

impl Turn {
    pub(super) fn new(
        adapter: &CodexAdapter,
        cwd: &Path,
        resume: Option<&str>,
        instructions: Option<&str>,
        prompt: String,
    ) -> Self {
        Self {
            stdin: None,
            cwd: cwd.into(),
            instructions: instructions.map(str::to_owned),
            prompt,
            model: adapter.model_override.clone(),
            effort: adapter.effort.map(|e| e.as_str().into()),
            resume: resume
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            thread: None,
            turn: None,
            commands: HashMap::new(),
            profile: crate::sandbox::needs_database_guard(),
        }
    }

    fn send(&mut self, msg: Value) -> Result<(), AdapterError> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| failure("Codex input is closed"))?;
        writeln!(stdin, "{msg}")?;
        stdin.flush()?;
        Ok(())
    }

    pub(super) fn initialize(&mut self, stdin: ChildStdin) -> Result<(), AdapterError> {
        self.stdin = Some(stdin);
        self.send(json!({"id":1,"method":"initialize","params":{
            "clientInfo":{"name":"dingo","title":"Dingo","version":env!("CARGO_PKG_VERSION")},
            // Or Codex leaves out which limits a command asks to lift.
            "capabilities":{"experimentalApi":true}
        }}))
    }

    fn response(
        &mut self,
        msg: &Value,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        if let Some(err) = msg["error"]["message"].as_str() {
            return Err(failure(err));
        }
        let result = &msg["result"];
        match msg["id"].as_u64() {
            Some(1) => {
                self.send(json!({"method":"initialized","params":{}}))?;
                // Delegate-only Alpha never writes the workspace itself; anything beyond
                // reads must come back through the approval gate.
                let sandbox = if current_run_context().is_some_and(|c| c.actor.delegate_only) {
                    "read-only"
                } else {
                    "workspace-write"
                };
                let mut params = json!({"cwd":self.cwd,
                    "approvalPolicy":"on-request","model":self.model,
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
                    cli: CliKind::Codex,
                    model: result["model"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| self.model.clone()),
                    session_id: self.thread.clone(),
                });
                self.send(json!({"id":3,"method":"turn/start","params":{
                    "threadId":thread,"cwd":self.cwd,"approvalPolicy":"on-request",
                    "model":self.model,"effort":self.effort,
                    "input":[{"type":"text","text":self.prompt}]
                }}))
            }
            Some(3) => {
                let id = result["turn"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| failure("Missing Codex turn id"))?;
                self.turn = Some(id.into());
                Ok(())
            }
            _ => Err(failure("Unexpected Codex response id")),
        }
    }

    pub(super) fn receive(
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
            let result = match method {
                "item/commandExecution/requestApproval" => {
                    waiting.store(true, Ordering::Release);
                    let item = p["itemId"].as_str().and_then(|id| self.commands.get(id));
                    // Codex's own subagents have threads of their own in this process.
                    let ours = same_turn || (!same_thread && self.turn.is_some());
                    let accept = ours && approve_command(p, item, &self.cwd);
                    waiting.store(false, Ordering::Release);
                    if is_run_cancelled() {
                        return Err(AdapterError::Cancelled);
                    }
                    json!({"decision":if accept {"accept"} else {"decline"}})
                }
                "item/fileChange/requestApproval" => json!({"decision":"decline"}),
                "item/permissions/requestApproval" => json!({"permissions":{},"scope":"turn"}),
                "mcpServer/elicitation/request" => json!({"action":"decline","content":null}),
                _ => {
                    self.send(json!({"id":id,"error":{"code":-32601,"message":"Unsupported Codex request"}}))?;
                    return Ok(false);
                }
            };
            self.send(json!({"id":id,"result":result}))?;
            return Ok(false);
        }

        match method {
            "item/started" if same_turn && p["item"]["type"] == "commandExecution" => {
                let item = &p["item"];
                if let Some(id) = item["id"].as_str() {
                    self.commands.insert(
                        id.to_owned(),
                        json!({"command":item["command"],"cwd":item["cwd"]}),
                    );
                }
            }
            "item/completed" if same_turn => {
                if let Some(id) = p["item"]["id"].as_str() {
                    self.commands.remove(id);
                }
                super::codex_item(&p["item"], emit);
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
            "turn/completed"
                if same_thread
                    && self.turn.is_some()
                    && p["turn"]["id"].as_str() == self.turn.as_deref() =>
            {
                self.stdin.take();
                match p["turn"]["status"].as_str() {
                    Some("completed") => emit(AgentEvent::Completed { summary: None }),
                    Some("interrupted") => return Err(AdapterError::Cancelled),
                    _ => {
                        return Err(failure(
                            p["turn"]["error"]["message"]
                                .as_str()
                                .unwrap_or("Codex turn failed"),
                        ))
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

fn approve_command(params: &Value, item: Option<&Value>, root: &Path) -> bool {
    let Some(ctx) = current_run_context() else {
        return false;
    };
    let Some(handler) = ctx.approval_handler.as_ref() else {
        return false;
    };
    if is_run_cancelled() || ctx.read_only || ctx.permission_policy.mode == PermissionMode::ReadOnly
    {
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
    let cwd = field("cwd").map(Path::new).unwrap_or(root);
    let input = json!({"command":command,"path":cwd});
    let control = crate::permissions::ControlPaths::new(
        &ctx.data_dir,
        &ctx.project_root,
        crate::config::user_home_dir().as_deref(),
    );
    if crate::permissions::actor_tool_denial(
        &ctx.actor,
        &ctx.permission_policy,
        root,
        &control,
        "bash",
        &json!({"command": command.unwrap_or_default()}),
    )
    .is_some()
    {
        return false;
    }
    if matches!(
        evaluate_permission_in_workspace(&ctx.permission_policy, root, "bash", &input),
        PermissionDecision::Deny(_)
    ) {
        return false;
    }
    // Outside the sandbox nothing else keeps a command from the database.
    if command.is_some_and(|command| command.contains("state.db")) {
        return false;
    }
    let mut preview = json!({"command":command,"cwd":cwd});
    for key in ["reason", "networkApprovalContext", "additionalPermissions"] {
        if !params[key].is_null() {
            preview[key] = params[key].clone();
        }
    }
    handler(ApprovalRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        run_id: ctx.run_id,
        tool_name: "bash".into(),
        summary: if host.is_some() {
            "Allow this Codex network request?"
        } else if params["additionalPermissions"]["network"]["enabled"] == true {
            "Allow this Codex command to use the network once?"
        } else {
            "Allow this Codex command outside its sandbox once?"
        }
        .into(),
        input_preview: redact_secrets(&preview.to_string()),
        input_json: input.to_string(),
    })
}
