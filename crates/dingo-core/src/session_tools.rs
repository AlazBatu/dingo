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

pub(crate) fn register(ctx: &ToolRunContext, cwd: &Path) -> Option<Registration> {
    if ctx.read_only
        || ctx.permission_policy.mode == PermissionMode::ReadOnly
        || ctx.approval_handler.is_none()
    {
        return None;
    }
    let id = uuid::Uuid::new_v4().to_string();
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

pub fn schemas() -> Value {
    json!([
        {"name":"spawn_subagent","description":"Delegate a task to a tracked Dingo child. Returns the child ID immediately. Use read_subagent to check progress.",
         "inputSchema":{"type":"object","properties":{"prompt":{"type":"string"},"role":{"type":"string","enum":["worker","reviewer","planner"]},"worker":{"type":"string","description":"Optional override. Omit to use Dingo's configured Pack Routing for the chosen role."}},"required":["prompt"],"additionalProperties":false}},
        {"name":"read_subagent","description":"List the current Dingo session's children and their results.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {"name":"project_tests","description":"Run the project's locked offline Cargo workspace tests under Dingo permission checks. Includes local TCP and sandbox tests.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}}
    ])
}

fn operation(name: &str, args: &Value) -> Result<(&'static str, Value), String> {
    let fields = args.as_object().ok_or("expected a JSON object")?;
    match name {
        "spawn_subagent"
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "prompt" | "role" | "worker")) =>
        {
            let prompt = args["prompt"]
                .as_str()
                .filter(|p| !p.trim().is_empty())
                .ok_or("missing prompt")?;
            let role = args["role"].as_str().unwrap_or("worker");
            if !matches!(role, "worker" | "reviewer" | "planner") {
                return Err("unsupported child role".into());
            }
            Ok((
                "spawn_subagent",
                json!({"prompt":prompt,"worker":args["worker"],"role":role,"wait":false}),
            ))
        }
        "read_subagent" if fields.is_empty() => Ok(("read_subagent", json!({}))),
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
    if live.mode == Some(PermissionMode::ReadOnly)
        || ctx.read_only
        || ctx.permission_policy.mode == PermissionMode::ReadOnly
    {
        return Err("Dingo is read-only".into());
    }
    if live.mode == Some(PermissionMode::Ask) {
        ctx.permission_policy.mode = PermissionMode::Ask;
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
        // unsandboxed code execution unless explicitly approved.
        if session.sandbox.mode == sandbox::SandboxMode::Off
            && ctx.permission_policy.mode == PermissionMode::Auto
        {
            ctx.permission_policy.mode = PermissionMode::Ask;
        }
    }
    let _guard = tools::enter_run_context(ctx);
    let cfg = &session.sandbox;
    let _sandbox_guard = sandbox::enter_sandbox(cfg.mode, cfg.extra_writable.clone(), cfg.network);
    let result = tools::execute_tool(&session.cwd, tool, &input);
    if result.is_error {
        Err(result.output)
    } else {
        Ok(result.output)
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
            delegate_only: false,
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
    fn only_scoped_operations_are_accepted() {
        assert!(operation("bash", &json!({})).is_err());
        assert!(operation("project_tests", &json!({"command":"echo other"})).is_err());
        assert!(operation("read_subagent", &json!({"run_id":"other"})).is_err());
        assert!(operation("spawn_subagent", &json!({"prompt":"test","no_review":true})).is_err());
        assert_eq!(
            operation("spawn_subagent", &json!({"prompt":"review"}))
                .unwrap()
                .1["wait"],
            false
        );
        assert!(call("expired", "project_tests", &json!({}), &live_mode(None)).is_err());
    }
}
