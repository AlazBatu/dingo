//! Scoped tools for external CLI sessions. Only the daemon owns the run context.
use crate::permissions::PermissionMode;
use crate::sandbox::{self, SandboxConfig};
use crate::tools::{self, ToolRunContext};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

struct Session {
    ctx: ToolRunContext,
    cwd: PathBuf,
    sandbox: SandboxConfig,
    calls: std::sync::atomic::AtomicU32,
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    static ACTIVE: OnceLock<Mutex<HashMap<String, Arc<Session>>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

pub(crate) struct Registration(pub String);

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut active) = sessions().lock() {
            active.remove(&self.0);
        }
    }
}

/// Lets a CLI that still has the tools of an earlier turn use them in the present one.
pub(crate) fn pass_on(present: &Registration, earlier: &Registration) {
    if let Ok(mut active) = sessions().lock() {
        if let Some(session) = active.get(&present.0).cloned() {
            active.insert(earlier.0.clone(), session);
        }
    }
}

pub(crate) fn register(ctx: &ToolRunContext, cwd: &Path) -> Option<Registration> {
    if ctx.read_only || ctx.permission_policy.mode == PermissionMode::ReadOnly {
        return None;
    }
    register_scoped(ctx, cwd, "")
}

pub(crate) fn register_board(ctx: &ToolRunContext, cwd: &Path) -> Option<Registration> {
    ctx.actor.bot_id.as_ref()?;
    register_scoped(ctx, cwd, "board-")
}

/// For an agent that gets no other session tool.
pub(crate) fn register_browser(ctx: &ToolRunContext, cwd: &Path) -> Option<Registration> {
    if !crate::browser::available(ctx) {
        return None;
    }
    register_scoped(ctx, cwd, "browser-")
}

fn register_scoped(ctx: &ToolRunContext, cwd: &Path, prefix: &str) -> Option<Registration> {
    // Whoever reaches Dingo's socket can start an agent that knows no private folders, so it is
    // closed for the CLI, and these tools with it.
    if !sandbox::global_sandbox().private.is_empty() {
        return None;
    }
    let id = format!("{prefix}{}", uuid::Uuid::new_v4());
    sessions().lock().ok()?.insert(
        id.clone(),
        Arc::new(Session {
            ctx: ctx.clone(),
            cwd: cwd.to_owned(),
            sandbox: sandbox::global_sandbox(),
            calls: Default::default(),
        }),
    );
    Some(Registration(id))
}

/// The names of all session tools. Dingo checks every call itself, so a CLI need not ask as well.
pub(crate) fn names() -> Vec<String> {
    schemas()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str())
        .chain([crate::browser::TOOL])
        .map(str::to_owned)
        .collect()
}

/// The tools of Dingo in a session of Alpha. Its instructions name no other.
pub(crate) fn names_in_session(
    provider: crate::adapter::ProviderId,
    has_daemon: bool,
    read_only: bool,
    delegate_only: bool,
) -> Vec<String> {
    let of = |tools: Vec<Value>| -> Vec<String> {
        let name = |tool: &Value| tool["name"].as_str().map(str::to_owned);
        tools.iter().filter_map(name).collect()
    };
    if provider.provider().program().is_none() {
        of(tools::tool_schemas())
    } else if has_daemon && read_only {
        of(chat_schemas())
    } else if has_daemon {
        names()
    } else if delegate_only {
        of(dispatch_schemas().as_array().cloned().unwrap_or_default())
    } else {
        Vec::new()
    }
}

const WORKFLOW_TOOLS: [&str; 3] = ["list_workflows", "run_workflow", "create_workflow"];

/// The workflow tools of the API models, for a CLI. A CLI does not wait hours for one answer,
/// so there a workflow goes on in the background.
fn workflow_schemas() -> impl Iterator<Item = Value> {
    let tools = tools::tool_schemas().into_iter();
    tools
        .filter(|tool| WORKFLOW_TOOLS.iter().any(|name| tool["name"] == *name))
        .map(|mut tool| {
            let mut input = tool["input_schema"].take();
            input["additionalProperties"] = json!(false);
            let mut said = tool["description"].as_str().unwrap_or_default().to_owned();
            if tool["name"] == "run_workflow" {
                said.push_str(" Answers at once with its ID and with the model of every step. wait_subagent and stop_subagent take that ID too.");
            }
            json!({"name": tool["name"], "description": said, "inputSchema": input})
        })
}

/// Tools every bot gets: talking to other bots, and to the user.
pub fn chat_schemas() -> Vec<Value> {
    let mut out = crate::store::board::schemas("inputSchema");
    out.extend(crate::store::decisions::schemas("inputSchema"));
    out
}

fn chat_tool(name: &str) -> Option<&'static str> {
    crate::store::board::TOOLS
        .iter()
        .chain(&crate::store::decisions::TOOLS)
        .find(|&&t| t == name)
        .copied()
}

pub fn schemas() -> Value {
    let mut schemas = json!([
        {"name":"spawn_subagent","description":"Delegate a task to a temporary tracked Dingo child subagent (NOT a persistent bot). Returns the child ID immediately.",
         "inputSchema":{"type":"object","properties":{"prompt":{"type":"string"},"role":{"type":"string","enum":["Hunter","Scout","Watchdog"]},"model":{"type":"string","description":tools::CHOSEN_MODEL},"effort":{"type":"string","enum":["low","medium","high","xhigh"],"description":tools::CHOSEN_EFFORT},"isolated":{"type":"boolean","description":"Give the child a worktree and branch of its own, so that it runs at the same time as the other children that write. Without it they share one worktree and write one after another. Default false."}},"required":["prompt"],"additionalProperties":false}},
        {"name":"start_session","description":"Start a new session of its own in this project, next to this one, when the user asks for one. It is not a subagent: the user follows it in the sidebar and you get no result. The user is asked before it starts.",
         "inputSchema":{"type":"object","properties":{"prompt":{"type":"string","description":"The first message, complete in itself."},"model":{"type":"string","description":tools::CHOSEN_MODEL},"effort":{"type":"string","enum":["low","medium","high","xhigh"],"description":tools::CHOSEN_EFFORT}},"required":["prompt"],"additionalProperties":false}},
        {"name":"wait_subagent","description":"Wait until a child subagent finishes and return its result, when `next` in the answer of spawn_subagent says so. On timed_out call it again.",
         "inputSchema":{"type":"object","properties":{"run_id":{"type":"string","description":"Child ID from spawn_subagent."},"timeout_secs":{"type":"integer","description":"Default 300, at most 600."}},"required":["run_id"],"additionalProperties":false}},
        {"name":"read_subagent","description":"List the current Dingo session's child subagents and their results.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {"name":"message_subagent","description":tools::MESSAGE_SUBAGENT,
         "inputSchema":{"type":"object","properties":{"run_id":{"type":"string","description":"ID of a subagent you started, or of one below it."},"message":{"type":"string"}},"required":["run_id","message"],"additionalProperties":false}},
        {"name":"stop_subagent","description":tools::STOP_SUBAGENT,
         "inputSchema":{"type":"object","properties":{"run_id":{"type":"string","description":"ID of a subagent you started, or of one below it."}},"required":["run_id"],"additionalProperties":false}},
        {"name":"list_bots","description":"List all persistent Dingo bots (Alpha, Hunter, Scout, Watchdog, and custom bots) with their profiles, roles, skills, colors, avatars, and active revision versions.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {"name":"delete_bot","description":tools::DELETE_BOT_DESCRIPTION,
         "inputSchema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}},
        {"name":"save_bot","description":"Create or update a persistent Dingo bot definition. Alpha may create/edit other bots directly; editing Alpha's own instructions creates a pending revision awaiting user approval.",
         "inputSchema":{"type":"object","properties":{
           "id":{"type":"string","description":"Lowercase bot id ([a-z0-9_-])."},
           "name":{"type":"string"},
           "role":{"type":"string","description":"Pack role: Hunter, Scout, Watchdog (or a custom role name)."},
           "instructions":{"type":"string"},
           "color":{"type":"string"},
           "avatar":{"type":"string","description":"Omit: a new bot gets a random dingo face. Only a value read from list_bots is accepted."},
           "soul":{"type":"string"},
           "skills":{"type":"array","items":{"type":"string"}},
           "read_only":{"type":"boolean"},
           "ask":{"type":"boolean"}
         },"required":["id"],"additionalProperties":false}},
        {"name":"list_runs","description":"List active or recent Dingo sessions (root sessions by default, including legacy Alpha sessions) without touching the filesystem.",
         "inputSchema":{"type":"object","properties":{
           "status":{"type":"string","description":"Optional: 'active', 'all', or a status like 'completed', 'running', 'failed'."},
           "bot_id":{"type":"string"},
           "include_subagents":{"type":"boolean"},
           "limit":{"type":"integer"}
         },"additionalProperties":false}},
        {"name":"read_run_logs","description":"Read metadata and recent event logs for a Dingo session by ID or prefix.",
         "inputSchema":{"type":"object","properties":{
           "run_id":{"type":"string"},
           "limit":{"type":"integer"}
         },"required":["run_id"],"additionalProperties":false}},
        {"name":"memory_search","description":"Search persistent Dingo memory entries.",
         "inputSchema":{"type":"object","properties":{
           "query":{"type":"string"},
           "kind":{"type":"string"},
           "limit":{"type":"integer"}
         },"required":["query"],"additionalProperties":false}},
        {"name":"memory_get","description":"Fetch full details of a persistent Dingo memory entry by ID.",
         "inputSchema":{"type":"object","properties":{
           "id":{"type":"integer"}
         },"required":["id"],"additionalProperties":false}},
        {"name":"project_tests","description":"Run the project's locked offline Cargo workspace tests under Dingo permission checks. Includes local TCP and sandbox tests.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}}
    ]);
    schemas.as_array_mut().unwrap().extend(workflow_schemas());
    schemas.as_array_mut().unwrap().extend(chat_schemas());
    schemas
        .as_array_mut()
        .unwrap()
        .push(crate::store::routines::schema("inputSchema"));
    schemas
}

fn operation(name: &str, args: &Value) -> Result<(&'static str, Value), String> {
    let fields = args.as_object().ok_or("expected a JSON object")?;
    if let Some(tool) = chat_tool(name) {
        return Ok((tool, args.clone()));
    }
    match name {
        crate::browser::TOOL => Ok((crate::browser::TOOL, args.clone())),
        "create_routine" => Ok(("create_routine", args.clone())),
        "spawn_subagent"
            if fields.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "prompt" | "role" | "model" | "effort" | "isolated"
                )
            }) =>
        {
            let prompt = args["prompt"]
                .as_str()
                .filter(|p| !p.trim().is_empty())
                .ok_or("missing prompt")?;
            let role = crate::role_id_for_name(args["role"].as_str().unwrap_or("hunter"));
            if !matches!(role.as_str(), "hunter" | "watchdog" | "scout") {
                return Err("unsupported child role".into());
            }
            let mut input = json!({"prompt":prompt,"role":role,"wait":false});
            for key in ["model", "effort"] {
                if let Some(value) = args[key].as_str().filter(|v| !v.trim().is_empty()) {
                    input[key] = json!(value);
                }
            }
            if let Some(value) = args.get("isolated") {
                input["isolated"] =
                    json!(value.as_bool().ok_or("isolated must be true or false")?);
            }
            Ok(("spawn_subagent", input))
        }
        "start_session"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "prompt" | "model" | "effort")) =>
        {
            if args["prompt"]
                .as_str()
                .map_or(true, |p| p.trim().is_empty())
            {
                return Err("missing prompt".into());
            }
            Ok(("start_session", args.clone()))
        }
        "wait_subagent"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "run_id" | "timeout_secs")) =>
        {
            Ok(("wait_subagent", args.clone()))
        }
        "read_subagent" if fields.is_empty() => Ok(("read_subagent", json!({}))),
        "message_subagent"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "run_id" | "message")) =>
        {
            Ok(("message_subagent", args.clone()))
        }
        "stop_subagent" if fields.keys().all(|k| k == "run_id") => {
            Ok(("stop_subagent", args.clone()))
        }
        "list_workflows" if fields.is_empty() => Ok(("list_workflows", json!({}))),
        "run_workflow"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "name" | "task" | "models")) =>
        {
            let task = args["task"].as_str().unwrap_or_default();
            if task.trim().is_empty() {
                return Err("missing task".into());
            }
            let mut input = args.clone();
            input["wait"] = json!(false);
            Ok(("run_workflow", input))
        }
        "create_workflow"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "name" | "description" | "scope" | "steps")) =>
        {
            Ok(("create_workflow", args.clone()))
        }
        "list_bots" if fields.is_empty() => Ok(("list_bots", json!({}))),
        "delete_bot"
            if fields.len() == 1 && args["id"].as_str().is_some_and(|id| !id.trim().is_empty()) =>
        {
            Ok(("delete_bot", args.clone()))
        }
        "save_bot"
            if fields.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "id" | "name"
                        | "role"
                        | "instructions"
                        | "color"
                        | "avatar"
                        | "soul"
                        | "skills"
                        | "read_only"
                        | "ask"
                )
            }) =>
        {
            if args["id"].as_str().map_or(true, |s| s.trim().is_empty()) {
                return Err("missing id".into());
            }
            Ok(("save_bot", args.clone()))
        }
        "list_runs"
            if fields.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "status" | "bot_id" | "include_subagents" | "limit"
                )
            }) =>
        {
            Ok(("list_runs", args.clone()))
        }
        "read_run_logs"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "run_id" | "limit")) =>
        {
            if args["run_id"]
                .as_str()
                .map_or(true, |s| s.trim().is_empty())
            {
                return Err("missing run_id".into());
            }
            Ok(("read_run_logs", args.clone()))
        }
        "memory_search"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "query" | "kind" | "limit")) =>
        {
            Ok(("memory_search", args.clone()))
        }
        "memory_get" if fields.keys().all(|k| k == "id") && args.get("id").is_some() => {
            Ok(("memory_get", args.clone()))
        }
        "project_tests" if fields.is_empty() => Ok((
            "bash",
            json!({"command":"cargo test --locked --offline --workspace","timeout_secs":600}),
        )),
        _ => Err("unsupported Dingo tool or arguments".into()),
    }
}

/// Snapshot of live daemon policy overrides applied when a scoped session tool runs.
#[derive(Debug, Clone, Default)]
pub(crate) struct LivePolicyOverrides {
    pub mode: Option<PermissionMode>,
    pub enabled_tools: Option<Vec<String>>,
    pub disabled_tools: Vec<String>,
}

pub(crate) fn call(
    id: &str,
    name: &str,
    args: &Value,
    live: &LivePolicyOverrides,
) -> Result<String, String> {
    let session = sessions()
        .lock()
        .map_err(|_| "session registry unavailable")?
        .get(id)
        .cloned()
        .ok_or("Dingo turn has ended")?;
    let mut ctx = session.ctx.clone();
    if ctx.max_tool_calls > 0
        && session
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= ctx.max_tool_calls
    {
        return Err("Dingo tool budget exhausted".into());
    }
    let (tool, input) = operation(name, args)?;
    let chat = chat_tool(tool).is_some();
    // These only write what the user is asked or told, so a planning agent may use them too.
    let decision = crate::store::decisions::TOOLS.contains(&tool);
    let browser = tool == crate::browser::TOOL;
    if id.starts_with("browser-") && !browser {
        return Err("Browser tool only".into());
    }
    if id.starts_with("board-") && !chat && !browser {
        return Err("Chat tools only".into());
    }
    if (live.mode == Some(PermissionMode::ReadOnly) && tool != "read_board" && !decision)
        || ((ctx.read_only || ctx.permission_policy.mode == PermissionMode::ReadOnly) && !chat)
    {
        return Err("Dingo is read-only".into());
    }
    if live.mode == Some(PermissionMode::Ask) {
        ctx.permission_policy.mode = PermissionMode::Ask;
        ctx.permission_policy.never_asks = false;
    }
    if let Some(ref enabled) = live.enabled_tools {
        ctx.permission_policy.enabled_tools = Some(enabled.clone());
    }
    for disabled in &live.disabled_tools {
        if !ctx
            .permission_policy
            .disabled_tools
            .iter()
            .any(|d| d == disabled)
        {
            ctx.permission_policy.disabled_tools.push(disabled.clone());
        }
    }
    if name == "project_tests" {
        if !session.cwd.join("Cargo.toml").is_file() {
            return Err("No Cargo.toml in this session workspace".into());
        }
        // Codex can modify build.rs / .cargo/config.toml inside its workspace. When Dingo's OS
        // sandbox is off, executing `cargo test` outside Codex's sandbox would allow arbitrary
        // unsandboxed code execution unless explicitly approved. Only the user's own `ask`
        // policy with `bash` in `allow` says not to ask.
        let policy = &mut ctx.permission_policy;
        let user_skips_prompts = policy.mode == PermissionMode::Ask && policy.allow_skips_prompts;
        if session.sandbox.mode == sandbox::SandboxMode::Off && !user_skips_prompts {
            policy.mode = PermissionMode::Ask;
            policy.allow.retain(|allowed| allowed != tool);
        }
    }
    let _guard = tools::enter_run_context(ctx);
    let _sandbox_guard = sandbox::enter_config(session.sandbox.clone());
    let result = tools::execute_tool(&session.cwd, tool, &input);
    if result.is_error {
        Err(result.output)
    } else if matches!(tool, "spawn_subagent" | "run_workflow") {
        Ok(with_next_step(&session.ctx, result.output))
    } else {
        Ok(result.output)
    }
}

/// Tells the lead how to get the result of the subagent or workflow it just started. Codex runs its model
/// again every few seconds during one long tool call, and each time reads the whole context, so
/// a chat on Codex ends its turn and the daemon wakes it. Whoever reports to somebody at the end
/// of the turn has to stay in it.
fn with_next_step(ctx: &ToolRunContext, output: String) -> String {
    let Ok(Value::Object(mut answer)) = serde_json::from_str(&output) else {
        return output;
    };
    let ends_turn = ctx.actor.bot_id.is_some()
        && matches!(
            ctx.actor.trigger.as_deref(),
            None | Some("user" | "bot_chat")
        )
        && crate::store::SqliteStore::open(&ctx.data_dir.join("state.db"))
            .and_then(|store| store.get_run(&ctx.run_id))
            .is_ok_and(|run| {
                run.is_some_and(|run| {
                    run.parent_run_id.is_none() && run.provider == crate::adapter::ProviderId::CODEX
                })
            });
    let next = if ends_turn {
        "Unless you have other work to do now, end your turn with one short sentence to the user. Dingo starts your next turn with the result when it is finished. Do not wait for it or check on it."
    } else {
        "Call wait_subagent with this ID when you need the result."
    };
    answer.insert("next".to_owned(), json!(next));
    Value::Object(answer).to_string()
}

/// Without a daemon the scoped session registry is unreachable over the socket, so a
/// delegate-only Alpha gets this endpoint instead: `spawn_subagent` runs a tracked
/// `dingo dispatch --parent <run>` and `read_subagent` lists that run's children.
/// Offered only when Dingo's own gate would allow `spawn_subagent` without a prompt.
pub(crate) fn dispatch_allowed(ctx: &ToolRunContext) -> bool {
    !ctx.read_only
        && ctx.actor.has(crate::actor::Capability::Spawn)
        && crate::permissions::evaluate_permission(
            &ctx.permission_policy,
            "spawn_subagent",
            &json!({}),
        ) == crate::permissions::PermissionDecision::Allow
}

/// Tools served by the daemon-less dispatch endpoint.
pub fn dispatch_schemas() -> Value {
    Value::Array(
        schemas()
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| {
                matches!(
                    tool["name"].as_str(),
                    Some("spawn_subagent" | "read_subagent")
                )
            })
            .cloned()
            .collect(),
    )
}

/// Runs one daemon-less delegation tool call for `parent` with the `dingo` binary `exe`.
pub fn dispatch_call(
    exe: &Path,
    data_dir: &Path,
    parent: &str,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    let (tool, input) = operation(name, args)?;
    match tool {
        "spawn_subagent" if input.get("model").or(input.get("effort")).is_some() => {
            Err("choosing a model needs the Dingo daemon".into())
        }
        "spawn_subagent" if input["isolated"] == true => {
            Err("a worktree of its own needs the Dingo daemon".into())
        }
        "spawn_subagent" => {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["dispatch", "--parent", parent, "--role"])
                .arg(input["role"].as_str().unwrap_or("hunter"));
            let output = cmd
                .arg("--json")
                .arg("--")
                .arg(input["prompt"].as_str().unwrap_or_default())
                .env("DINGO_RUN_ID", parent)
                .env("DINGO_DATA_DIR", data_dir)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("cannot run dingo dispatch: {e}"))?;
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if output.status.success() {
                Ok(stdout)
            } else {
                Err(if stderr.is_empty() { stdout } else { stderr })
            }
        }
        "read_subagent" => {
            let store = crate::store::SqliteStore::open(&data_dir.join("state.db"))
                .map_err(|e| e.to_string())?;
            let children = store.list_children(parent).map_err(|e| e.to_string())?;
            let terminal_ids: Vec<String> = children
                .iter()
                .filter(|c| crate::parent_notify::is_child_completion_status(c.status))
                .map(|c| c.id.clone())
                .collect();
            if !terminal_ids.is_empty() {
                let _ =
                    crate::inbox::acknowledge_child_completions(data_dir, parent, &terminal_ids);
            }
            let inspected: Vec<Value> = children.iter().map(tools::format_run_inspection).collect();
            serde_json::to_string_pretty(&json!({"parent_run_id": parent, "children": inspected}))
                .map_err(|e| e.to_string())
        }
        _ => Err("unsupported Dingo tool or arguments".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> ToolRunContext {
        ToolRunContext {
            run_id: "test".into(),
            data_dir: PathBuf::new(),
            project_root: PathBuf::new(),
            read_only: false,
            max_tool_calls: 4,
            cancel_flag: None,
            permission_policy: Default::default(),
            approval_handler: Some(Arc::new(|_| false)),
            actor: crate::actor::ActorContext::user(),
        }
    }

    fn live_mode(mode: Option<PermissionMode>) -> LivePolicyOverrides {
        LivePolicyOverrides {
            mode,
            ..Default::default()
        }
    }

    #[test]
    fn session_expires_and_never_grants_tools_to_read_only_roles() {
        let mut ctx = context();
        let cwd = Path::new(".");
        let scope = register(&ctx, cwd).unwrap();
        let id = scope.0.clone();
        assert!(call(
            &id,
            "project_tests",
            &json!({}),
            &live_mode(Some(PermissionMode::ReadOnly))
        )
        .unwrap_err()
        .contains("read-only"));
        drop(scope);
        assert!(call(&id, "read_subagent", &json!({}), &live_mode(None))
            .unwrap_err()
            .contains("ended"));
        ctx.read_only = true;
        assert!(register(&ctx, cwd).is_none());
        ctx.read_only = false;
        ctx.permission_policy.mode = PermissionMode::ReadOnly;
        assert!(register(&ctx, cwd).is_none());
    }

    #[test]
    fn register_exposes_delegation_tools_without_approval_handler() {
        let mut ctx = context();
        ctx.approval_handler = None;
        ctx.permission_policy.mode = PermissionMode::Auto;
        let scope = register(&ctx, Path::new("."))
            .expect("Auto delegate endpoint must register without a daemon approval handler");
        assert!(dispatch_allowed(&ctx));
        drop(scope);

        ctx.permission_policy.mode = PermissionMode::Ask;
        let scope = register(&ctx, Path::new(".")).expect("Ask registration still exposes tools");
        let err = call(&scope.0, "project_tests", &json!({}), &live_mode(None)).unwrap_err();
        assert!(err.contains("approval required"), "{err}");
    }

    #[test]
    fn full_access_of_the_cli_covers_dingos_own_tools() {
        use crate::adapter::ProviderId;
        use crate::providers::modes;
        let dir = std::env::temp_dir().join(format!("dingo-full-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = context();
        ctx.data_dir = dir.clone();
        let named = json!({"prompt": "work", "model": "claude-opus-5-6"});
        let asks =
            |ctx: &ToolRunContext| tools::check_call(ctx, &dir, "spawn_subagent", &named).is_err();
        let chosen = |ctx: &ToolRunContext| modes::with_choice(ctx.clone(), ProviderId::CLAUDE);
        assert!(asks(&chosen(&ctx)), "auto asks about a model of its own");
        modes::save(&dir, "claude", "full").unwrap();
        assert!(!asks(&chosen(&ctx)), "full access never asks");
        let codex = modes::with_choice(ctx.clone(), ProviderId::CODEX);
        assert!(asks(&codex), "the choice is for one CLI");
        ctx.permission_policy.mode = PermissionMode::Ask;
        assert!(asks(&chosen(&ctx)), "a session that asks keeps asking");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ask_and_tool_restrictions_are_checked_before_launch() {
        let mut ctx = context();
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        ctx.permission_policy.mode = PermissionMode::Ask;
        let scope = register(&ctx, cwd).unwrap();
        assert!(call(
            &scope.0,
            "project_tests",
            &json!({}),
            &live_mode(Some(PermissionMode::Auto))
        )
        .unwrap_err()
        .contains("denied by user"));

        // Even in Auto mode, unsandboxed project_tests must require approval.
        ctx.permission_policy.mode = PermissionMode::Auto;
        let auto_scope = register(&ctx, cwd).unwrap();
        assert!(
            call(&auto_scope.0, "project_tests", &json!({}), &live_mode(None))
                .unwrap_err()
                .contains("denied by user")
        );

        // Live disabled_tools overrides from the daemon apply immediately.
        let live_disabled = LivePolicyOverrides {
            disabled_tools: vec!["spawn_subagent".into()],
            ..Default::default()
        };
        assert!(call(
            &auto_scope.0,
            "spawn_subagent",
            &json!({"prompt":"test"}),
            &live_disabled
        )
        .unwrap_err()
        .contains("disabled"));

        ctx.permission_policy
            .disabled_tools
            .push("spawn_subagent".into());
        let scope = register(&ctx, cwd).unwrap();
        assert!(call(
            &scope.0,
            "spawn_subagent",
            &json!({"prompt":"test"}),
            &live_mode(None)
        )
        .unwrap_err()
        .contains("disabled"));
    }

    #[test]
    fn workflow_tools_keep_the_rules_of_the_permission_policy() {
        let dir = std::env::temp_dir().join(format!("dingo-st-wf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = context();
        ctx.data_dir = dir.clone();
        ctx.project_root = dir.clone();
        ctx.max_tool_calls = 0;
        let answer = |ctx: &ToolRunContext, name: &str, args: &Value| {
            let scope = register(ctx, &dir).unwrap();
            call(&scope.0, name, args, &live_mode(None))
        };
        let step = json!({"id":"a","role":"scout","prompt_template":"{task}"});
        let keep = json!({"name":"mine","description":"One step","steps":[step]});
        let mut with_model = keep.clone();
        with_model["steps"][0]["model"] = json!("claude-opus-5-6");
        let saved = dir.join(".dingo/workflows/mine.toml");

        let mut alpha = ctx.clone();
        alpha.actor = crate::actor::ActorContext::alpha();
        let listed = answer(&alpha, "list_workflows", &json!({})).unwrap();
        assert!(listed.contains("council"), "{listed}");
        let mut hunter = alpha.clone();
        hunter.actor = crate::actor::ActorContext::child_of(&alpha.actor);
        let err = answer(&hunter, "create_workflow", &keep).unwrap_err();
        assert!(err.contains("Admin"), "{err}");
        for ctx in [&alpha, &ctx] {
            let err = answer(ctx, "create_workflow", &with_model).unwrap_err();
            assert!(err.contains("denied by user"), "{err}");
        }
        assert!(!saved.exists());
        let mut yes = alpha.clone();
        yes.approval_handler = Some(Arc::new(|_| true));
        answer(&yes, "create_workflow", &with_model).unwrap();
        assert!(saved.exists());

        // Models cost money, so the user is asked about those of one start as well.
        let named = json!({"name":"council","task":"look","models":["gpt-6.3-astra"]});
        let err = answer(&alpha, "run_workflow", &named).unwrap_err();
        assert!(err.contains("denied by user"), "{err}");

        let run = json!({"name":"mine","task":"look"});
        alpha.permission_policy.mode = PermissionMode::Ask;
        let err = answer(&alpha, "run_workflow", &run).unwrap_err();
        assert!(err.contains("denied by user"), "{err}");
        for bad in [json!({"name":"mine"}), json!({"task":"look","parent":"x"})] {
            assert!(operation("run_workflow", &bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_scoped_operations_are_accepted() {
        assert!(operation("bash", &json!({})).is_err());
        assert!(operation("project_tests", &json!({"command":"echo other"})).is_err());
        assert!(operation("read_subagent", &json!({"run_id":"other"})).is_err());
        assert!(operation("spawn_subagent", &json!({"prompt":"test","no_review":true})).is_err());
        assert!(operation(
            "spawn_subagent",
            &json!({"prompt":"test","provider":"claude"})
        )
        .is_err());
        let isolated = |value: Value| {
            operation("spawn_subagent", &json!({"prompt":"work","isolated":value}))
                .map(|(_, input)| input["isolated"].clone())
        };
        assert_eq!(isolated(json!(true)), Ok(json!(true)));
        assert_eq!(isolated(json!(false)), Ok(json!(false)));
        assert!(isolated(json!("yes")).is_err());
        assert_eq!(
            schemas()[0]["inputSchema"]["properties"]["isolated"]["type"],
            "boolean"
        );
        assert_eq!(
            operation("spawn_subagent", &json!({"prompt":"review"}))
                .unwrap()
                .1["wait"],
            false
        );
        for (alias, expected) in [
            ("Hunter", "hunter"),
            ("Scout", "scout"),
            ("Watchdog", "watchdog"),
            ("hunter", "hunter"),
        ] {
            let (_, spawn) = operation("spawn_subagent", &json!({"prompt":"work","role":alias}))
                .expect("pack role name must be accepted");
            assert_eq!(spawn["role"], expected);
        }
        assert!(call("expired", "project_tests", &json!({}), &live_mode(None)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_endpoint_spawns_tracked_child_and_lists_children() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dingo-dispatch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fake-dingo");
        std::fs::write(
            &exe,
            "#!/bin/sh\nprintf '%s|' \"$@\"; printf 'run=%s data=%s' \"$DINGO_RUN_ID\" \"$DINGO_DATA_DIR\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(operation(
            "spawn_subagent",
            &json!({"prompt":"fix it","role":"Hunter","provider":"codex"})
        )
        .is_err());
        let out = dispatch_call(
            &exe,
            &dir,
            "parent-1",
            "spawn_subagent",
            &json!({"prompt":"fix it","role":"Hunter"}),
        )
        .unwrap();
        assert_eq!(
            out,
            format!(
                "dispatch|--parent|parent-1|--role|hunter|--json|--|fix it|run=parent-1 data={}",
                dir.display()
            )
        );
        assert!(dispatch_call(
            &exe,
            &dir,
            "p",
            "spawn_subagent",
            &json!({"prompt":"x","role":"tester"})
        )
        .is_err());
        assert!(dispatch_call(&exe, &dir, "p", "project_tests", &json!({})).is_err());

        let listed = dispatch_call(&exe, &dir, "parent-1", "read_subagent", &json!({})).unwrap();
        let listed: Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed["parent_run_id"], "parent-1");
        assert_eq!(listed["children"], json!([]));

        let names: Vec<_> = dispatch_schemas()
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["spawn_subagent", "read_subagent"]);

        let mut ctx = context();
        ctx.approval_handler = None;
        ctx.actor = crate::actor::ActorContext::alpha();
        assert!(dispatch_allowed(&ctx));
        ctx.permission_policy.mode = PermissionMode::Ask;
        assert!(!dispatch_allowed(&ctx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_chat_on_codex_ends_its_turn_while_a_subagent_works() {
        use crate::adapter::ProviderId;
        let dir = std::env::temp_dir().join(format!("dingo-st-next-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::SqliteStore::open(&dir.join("state.db")).unwrap();
        let next = |parent: Option<&str>, provider: ProviderId, trigger: &str| {
            let run = crate::store::RunRecord {
                routing: None,
                bot_id: None,
                bot_revision_id: None,
                project_id: None,
                trigger: None,
                id: uuid::Uuid::new_v4().to_string(),
                parent_run_id: parent.map(Into::into),
                role_name: "alpha".into(),
                project_root: dir.clone(),
                prompt: "check".into(),
                provider,
                watchdog: None,
                status: crate::engine::RunStatus::Running,
                merge_policy: crate::workspace::MergePolicy::ManualApproval,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                session_id: None,
                compacted_context: None,
                context_used: None,
                end: None,
                waits_until_ms: None,
                created_at_ms: 1,
                updated_at_ms: 1,
                summary: None,
                error: None,
                worktree_path: None,
                branch_name: None,
                base_branch: None,
                name: None,
            };
            store.insert_run(&run).unwrap();
            let mut ctx = context();
            ctx.data_dir = dir.clone();
            ctx.run_id = run.id;
            ctx.actor = crate::actor::ActorContext::alpha();
            ctx.actor.trigger = Some(trigger.into());
            let answer = with_next_step(&ctx, r#"{"child_run_id":"c"}"#.into());
            let answer: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(answer["child_run_id"], "c");
            answer["next"].as_str().unwrap().to_owned()
        };
        assert!(next(None, ProviderId::CODEX, "user").contains("end your turn"));
        for (parent, provider, trigger) in [
            (Some("p"), ProviderId::CODEX, "subagent"),
            (None, ProviderId::CLAUDE, "user"),
            (None, ProviderId::CODEX, "room"),
            (None, ProviderId::CODEX, "routine"),
        ] {
            let next = next(parent, provider, trigger);
            assert!(
                next.contains("wait_subagent"),
                "{provider} {trigger}: {next}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_and_session_inspection_tools_work_via_session_tools() {
        let dir = std::env::temp_dir().join(format!("dingo-st-bots-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::SqliteStore::open(&dir.join("state.db")).unwrap();
        let mut run = crate::store::RunRecord {
            routing: None,
            bot_id: Some("alpha".into()),
            bot_revision_id: None,
            project_id: None,
            trigger: Some("bot_chat".into()),
            id: "alpha-parent".into(),
            parent_run_id: None,
            role_name: "alpha".into(),
            project_root: dir.clone(),
            prompt: "check bots".into(),
            provider: crate::adapter::ProviderId::OPENCODE,
            watchdog: None,
            status: crate::engine::RunStatus::Completed,
            merge_policy: crate::workspace::MergePolicy::ManualApproval,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            session_id: None,
            compacted_context: None,
            context_used: None,
            end: None,
            waits_until_ms: None,
            created_at_ms: 1,
            updated_at_ms: 2,
            summary: Some("ok".into()),
            error: None,
            worktree_path: None,
            branch_name: None,
            base_branch: None,
            name: Some("Alpha-Test".into()),
        };
        store.pin_identity(&mut run).unwrap();
        store.insert_run(&run).unwrap();
        store
            .append_event(
                "alpha-parent",
                1,
                "assistant",
                &crate::adapter::AgentEvent::TextDelta {
                    text: "hello from alpha".into(),
                },
            )
            .unwrap();
        store
            .append_event(
                "alpha-parent",
                2,
                "assistant",
                &crate::adapter::AgentEvent::Thinking {
                    text: "private reasoning".into(),
                },
            )
            .unwrap();
        drop(store);

        let mut ctx = context();
        ctx.data_dir = dir.clone();
        ctx.project_root = dir.clone();
        ctx.run_id = "alpha-parent".into();
        ctx.actor = crate::actor::ActorContext::alpha();
        ctx.max_tool_calls = 16;
        let scope = register(&ctx, &dir).unwrap();

        let scoped = register_board(&ctx, &dir).unwrap();
        assert!(call(&scoped.0, "list_runs", &json!({}), &live_mode(None)).is_err());
        let dm = json!({"body":"hello","recipient":"hunter"});
        assert!(call(
            &scoped.0,
            "send_bot_message",
            &dm,
            &live_mode(Some(PermissionMode::ReadOnly))
        )
        .is_err());
        call(&scoped.0, "send_bot_message", &dm, &live_mode(None)).unwrap();
        let page = call(&scoped.0, "read_board", &json!({}), &live_mode(None)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&page).unwrap()["entries"][0]["body"],
            "hello"
        );

        let listed: Value = serde_json::from_str(
            &call(&scope.0, "list_bots", &json!({}), &live_mode(None)).unwrap(),
        )
        .unwrap();
        assert_eq!(listed["bots"].as_array().unwrap().len(), 4);

        let created: Value = serde_json::from_str(
            &call(
                &scope.0,
                "save_bot",
                &json!({"id":"ops","name":"Ops","role":"hunter","instructions":"Handles ops."}),
                &live_mode(None),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(created["status"], "active");
        let face = created["profile"]["avatar"].as_str().unwrap().to_owned();
        assert!(
            face.starts_with("seed:") && face[5..].parse::<u32>().is_ok(),
            "a bot Alpha creates is born with a random face: {face}"
        );

        // A look the UI cannot draw must not replace the one the bot has.
        let edit = |avatar: &str| -> Value {
            let args = json!({"id":"ops","avatar":avatar});
            serde_json::from_str(&call(&scope.0, "save_bot", &args, &live_mode(None)).unwrap())
                .unwrap()
        };
        assert_eq!(edit("fox emoji")["profile"]["avatar"], face.as_str());
        let chosen = "face:round.up.fold.mask.-.round.collar.-.2";
        assert_eq!(edit(chosen)["profile"]["avatar"], chosen);

        let delete = json!({"id":"ops"});
        assert!(operation("delete_bot", &json!({"id":"ops","force":true})).is_err());
        assert!(call(&scope.0, "delete_bot", &delete, &live_mode(None)).is_err());
        ctx.approval_handler = Some(Arc::new(|req| req.tool_name == "delete_bot"));
        let approved = register(&ctx, &dir).unwrap();
        assert!(call(
            &approved.0,
            "delete_bot",
            &delete,
            &live_mode(Some(PermissionMode::ReadOnly))
        )
        .is_err());
        assert!(call(
            &approved.0,
            "delete_bot",
            &json!({"id":"Alpha"}),
            &live_mode(None)
        )
        .is_err());
        let deleted: Value = serde_json::from_str(
            &call(&approved.0, "delete_bot", &delete, &live_mode(None)).unwrap(),
        )
        .unwrap();
        assert_eq!(deleted, json!({"bot_id":"ops","status":"deleted"}));
        let remaining: Value = serde_json::from_str(
            &call(&scope.0, "list_bots", &json!({}), &live_mode(None)).unwrap(),
        )
        .unwrap();
        assert_eq!(remaining["bots"].as_array().unwrap().len(), 4);

        let pending_self: Value = serde_json::from_str(
            &call(
                &scope.0,
                "save_bot",
                &json!({"id":"alpha","instructions":"updated prompt"}),
                &live_mode(None),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(pending_self["status"], "pending");

        let runs: Value = serde_json::from_str(
            &call(&scope.0, "list_runs", &json!({}), &live_mode(None)).unwrap(),
        )
        .unwrap();
        assert_eq!(runs["runs"].as_array().unwrap().len(), 1);

        let logs: Value = serde_json::from_str(
            &call(
                &scope.0,
                "read_run_logs",
                &json!({"run_id":"alpha-par"}),
                &live_mode(None),
            )
            .unwrap(),
        )
        .unwrap();
        // The run also holds a thinking event, which another model must not see.
        assert_eq!(logs["events_total"], 1);
        assert!(logs["events"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hello from alpha"));

        drop(scope);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsandboxed_project_tests_ask_even_when_bash_is_allowed() {
        let cwd = std::env::temp_dir().join(format!("dingo-pt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("Cargo.toml"), "not a manifest").unwrap();
        let answer = |mode, skips_prompts| {
            let mut ctx = context();
            ctx.data_dir = cwd.clone();
            ctx.permission_policy.mode = mode;
            ctx.permission_policy.allow = vec!["bash".into()];
            ctx.permission_policy.allow_skips_prompts = skips_prompts;
            let scope = register(&ctx, &cwd).unwrap();
            call(&scope.0, "project_tests", &json!({}), &live_mode(None))
        };
        for mode in [PermissionMode::Auto, PermissionMode::Ask] {
            let err = answer(mode, false).unwrap_err();
            assert!(err.contains("denied by user"), "{mode}: {err}");
        }
        // `allow` in the user's own `ask` policy means: do not ask me about bash.
        // The tests run, and fail because of the manifest.
        let ran = answer(PermissionMode::Ask, true).unwrap_err();
        assert!(ran.contains("[exit "), "{ran}");
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
