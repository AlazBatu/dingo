use super::super::*;

/// Which composer a failed follow-up should be restored into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowDraft {
    Chat,
    Subagent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    Ignore,
    /// Open an empty new-session draft that waits for the first message.
    NewDraft,
    SetWorker(CliKind),
    ToggleDiff,
    ToggleCommits,
    /// `/effort <level|default> [role]`: live effort for all roles, or for one role.
    SetEffort {
        effort: Option<dingo_core::config::EffortLevel>,
        role: Option<String>,
    },
    ExportReplay {
        path: Option<PathBuf>,
    },
    RunDoctor,
    ShowReplay,
    /// `/reload`: re-read project config, roles, skills, and MCP servers.
    Reload,
    OpenWeb {
        port: Option<u16>,
        open_browser: bool,
    },
    /// `/web stop`: shut down the background web UI server.
    StopWeb,
    RetryRun,
    SetReviewer {
        enabled: bool,
        worker: Option<CliKind>,
        model: Option<String>,
    },
    SetToolProfile {
        enabled_tools: Option<Vec<String>>,
        disabled_tools: Vec<String>,
    },
    ConfirmMerge {
        squash: bool,
    },
    ConfirmDelete,
    MergeQueue {
        squash: bool,
    },
    CycleFilter,
    Quit,
    Start {
        project_root: PathBuf,
        prompt: String,
        worker: CliKind,
        parent_run_id: Option<String>,
        role_name: String,
        no_review: bool,
    },
    Spawn {
        parent_run_id: Option<String>,
        project_root: PathBuf,
        prompt: String,
        worker: CliKind,
        role_name: String,
    },
    ListRoles,
    Fork {
        run_id: String,
    },
    Search {
        query: String,
    },
    Rename {
        run_id: String,
        name: String,
    },
    ToggleSubagentPane,
    ToggleSidebar,
    ShowHelp,
    ListTodos,
    ShowTasks,
    ListThemes,
    SetTheme(super::super::theme::Theme),
    ShowContext,
    ShowUsage {
        scope: dingo_core::store::UsageScope,
    },
    RunGoal {
        goal: String,
        verify_command: Option<String>,
        allow_no_verify: bool,
        max_iterations: Option<u32>,
    },
    ListWorkflows,
    RunWorkflow {
        workflow_name: Option<String>,
        task: String,
    },
    Compact {
        run_id: String,
    },
    SetCompactThreshold(u8),
    Copy {
        all: bool,
    },
    /// `/paste`: attach the clipboard image (PNG/JPEG) to the prompt.
    PasteImage,
    /// `/key`: show API key status for supported providers.
    ShowApiKeys,
    /// `/login` (aliases `/auth`, `/providers`): interactive Connections overlay.
    OpenLoginModal,
    /// `/key <provider> <api-key>`: store API key in macOS Keychain.
    SetApiKey {
        provider: String,
        api_key: String,
    },
    /// `/key <provider> clear`: remove API key from macOS Keychain.
    ClearApiKey {
        provider: String,
    },
    ShowSkill {
        name: String,
    },
    RunSkill {
        name: String,
        prompt: String,
    },
    ListSkills,
    Cancel {
        run_id: String,
    },
    SetPermissionMode(PermissionMode),
    SetRoleModel {
        role: String,
        worker: Option<CliKind>,
        model: Option<String>,
    },
    Rewind {
        run_id: String,
        steps: usize,
    },
    /// Argument-less `/rewind`: list checkpoints so the user can pick one.
    RewindList {
        run_id: String,
    },
    Compare {
        workers: Vec<CliKind>,
        prompt: String,
    },
    Advise {
        project_root: PathBuf,
        prompt: String,
        worker: CliKind,
    },
    ListMcp,
    McpEnable {
        name: String,
    },
    McpDisable {
        name: String,
    },
    McpTest {
        name: String,
    },
    McpAdd {
        name: String,
        command: String,
        args: Vec<String>,
    },
    McpRemove {
        name: String,
    },
    Follow {
        run_id: String,
        prompt: String,
        /// Composer to restore the text into when the daemon write fails.
        draft: FollowDraft,
    },
    ListMemory {
        query: Option<String>,
    },
    Remember {
        note: String,
    },
    Handoff,
    DocsCheck,
    DocsResolve,
    ToggleAllProjects,
    ShowQuota {
        refresh: bool,
    },
    Notice(String),
}

pub fn parse_input_action(
    raw: &str,
    selected_run_id: Option<&str>,
    project_root: &Path,
    default_worker: CliKind,
) -> InputAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return InputAction::Ignore;
    }

    if let Some(action) = super::super::theme::parse_theme_command(trimmed) {
        return action;
    }
    if let Some(action) = parse_view_command(trimmed) {
        return action;
    }

    match trimmed {
        "/diff" => return InputAction::ToggleDiff,
        "/commits" => return InputAction::ToggleCommits,
        "/effort" => {
            return InputAction::Notice(
                "usage: /effort <low|medium|high|xhigh|default> [role]".to_owned(),
            );
        }
        "/export" => return InputAction::ExportReplay { path: None },
        "/doctor" => return InputAction::RunDoctor,
        "/replay" => return InputAction::ShowReplay,
        "/reload" => return InputAction::Reload,
        _ if trimmed.starts_with("/reload ") => {
            return InputAction::Notice(
                "usage: /reload  (reload project config, roles, skills, and MCP servers)"
                    .to_owned(),
            );
        }
        "/web" => {
            return InputAction::OpenWeb {
                port: None,
                open_browser: true,
            };
        }
        "/web stop" => return InputAction::StopWeb,
        "/retry" => return InputAction::RetryRun,
        "/reviewer" => {
            return InputAction::Notice("usage: /reviewer <off|on|backend> [model]".to_owned());
        }
        "/reviewer off" | "/reviewer none" => {
            return InputAction::SetReviewer {
                enabled: false,
                worker: None,
                model: None,
            };
        }
        "/reviewer on" => {
            return InputAction::SetReviewer {
                enabled: true,
                worker: None,
                model: None,
            };
        }
        "/tools" | "/tools reset" => {
            return InputAction::SetToolProfile {
                enabled_tools: None,
                disabled_tools: Vec::new(),
            };
        }
        "/merge" => return InputAction::ConfirmMerge { squash: false },
        "/merge squash" => return InputAction::ConfirmMerge { squash: true },
        "/delete" => return InputAction::ConfirmDelete,
        "/merge-queue" => return InputAction::MergeQueue { squash: false },
        "/merge-queue squash" => return InputAction::MergeQueue { squash: true },
        "/filter" => return InputAction::CycleFilter,
        "/skills" => return InputAction::ListSkills,
        "/roles" => return InputAction::ListRoles,
        "/workflows" => return InputAction::ListWorkflows,
        "/mcp" => return InputAction::ListMcp,
        _ if trimmed.starts_with("/mcp ") => {
            return parse_mcp_command(trimmed);
        }
        "/map" => return InputAction::ToggleSubagentPane,
        "/sidebar" => return InputAction::ToggleSidebar,
        "/all" => return InputAction::ToggleAllProjects,
        "/help" => return InputAction::ShowHelp,
        "/todos" => return InputAction::ListTodos,
        "/memory" => return InputAction::ListMemory { query: None },
        "/handoff" => return InputAction::Handoff,
        "/quota" => return InputAction::ShowQuota { refresh: false },
        "/quota refresh" => return InputAction::ShowQuota { refresh: true },
        "/docs" | "/docs check" => return InputAction::DocsCheck,
        "/docs resolve" => return InputAction::DocsResolve,
        "/remember" => return InputAction::Notice("usage: /remember <note>".to_owned()),
        "/goal" => {
            return InputAction::Notice(
                "usage: /goal [--verify \"<cmd>\" | --allow-no-verify] [--max-iter N] <objective>"
                    .to_owned(),
            );
        }
        "/fork" => {
            return match selected_run_id {
                Some(run_id) => InputAction::Fork {
                    run_id: run_id.to_owned(),
                },
                None => InputAction::Notice("select a session to fork".to_owned()),
            };
        }
        "/compact" => {
            return match selected_run_id {
                Some(run_id) => InputAction::Compact {
                    run_id: run_id.to_owned(),
                },
                None => InputAction::Notice("select a session to compact".to_owned()),
            };
        }
        "/cancel" => {
            return match selected_run_id {
                Some(run_id) => InputAction::Cancel {
                    run_id: run_id.to_owned(),
                },
                None => InputAction::Notice("select an active session to cancel".to_owned()),
            };
        }
        "/copy" => return InputAction::Copy { all: false },
        "/copy all" => return InputAction::Copy { all: true },
        "/paste" => return InputAction::PasteImage,
        "/login" | "/auth" | "/providers" => return InputAction::OpenLoginModal,
        "/key" => return InputAction::ShowApiKeys,
        _ => {}
    }

    if let Some(rest) = trimmed.strip_prefix("/key ") {
        let mut parts = rest.split_whitespace();
        let Some(raw_provider) = parts.next() else {
            return InputAction::ShowApiKeys;
        };
        let provider = match raw_provider.to_ascii_lowercase().as_str() {
            "refuseless" | "refuse-less" => "refuseless",
            "openai" => "openai",
            "openrouter" => "openrouter",
            "deepseek" => "deepseek",
            "anthropic" | "claude-api" => "anthropic",
            other => {
                return InputAction::Notice(format!(
                    "unknown API key provider '{other}' (supported: refuseless, openai, openrouter, deepseek, anthropic)"
                ));
            }
        };
        let Some(value) = parts.next() else {
            return InputAction::Notice(format!(
                "usage: /key {provider} <api-key>  (or /key {provider} clear)"
            ));
        };
        if parts.next().is_some() {
            return InputAction::Notice(format!(
                "usage: /key {provider} <api-key>  (key must not contain spaces)"
            ));
        }
        if matches!(
            value.to_ascii_lowercase().as_str(),
            "clear" | "delete" | "remove" | "unset"
        ) {
            return InputAction::ClearApiKey {
                provider: provider.to_owned(),
            };
        }
        return InputAction::SetApiKey {
            provider: provider.to_owned(),
            api_key: value.to_owned(),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/effort ") {
        let mut parts = rest.split_whitespace();
        let arg = parts.next().unwrap_or_default().to_ascii_lowercase();
        let role = parts
            .next()
            .map(|r| dingo_core::role_id_for_name(r).to_ascii_lowercase());
        if parts.next().is_some() {
            return InputAction::Notice(
                "usage: /effort <low|medium|high|xhigh|default> [role]".to_owned(),
            );
        }
        if arg == "default" || arg == "reset" || arg == "clear" {
            return InputAction::SetEffort { effort: None, role };
        }
        return match arg.parse::<dingo_core::config::EffortLevel>() {
            Ok(level) => InputAction::SetEffort {
                effort: Some(level),
                role,
            },
            Err(err) => InputAction::Notice(err),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/web ") {
        const WEB_USAGE: &str = "usage: /web [port] [--no-open|open] | /web stop";
        let mut port: Option<u16> = None;
        let mut open_browser = true;
        // `stop` only stands alone; mixed with a port or flag it is ambiguous.
        if rest.trim() == "stop" {
            return InputAction::StopWeb;
        }
        for tok in rest.split_whitespace() {
            if tok == "stop" {
                return InputAction::Notice(WEB_USAGE.to_owned());
            } else if tok == "open" {
                open_browser = true;
            } else if tok == "--no-open" {
                open_browser = false;
            } else if let Ok(p) = tok.parse::<u16>() {
                port = Some(p);
            } else {
                return InputAction::Notice(WEB_USAGE.to_owned());
            }
        }
        return InputAction::OpenWeb { port, open_browser };
    }

    if let Some(rest) = trimmed.strip_prefix("/export ") {
        let p = rest.trim();
        let path = if p.is_empty() {
            None
        } else {
            Some(PathBuf::from(p))
        };
        return InputAction::ExportReplay { path };
    }

    if let Some(rest) = trimmed.strip_prefix("/reviewer ") {
        let mut parts = rest.split_whitespace();
        let Some(first) = parts.next() else {
            return InputAction::Notice("usage: /reviewer <off|on|backend> [model]".to_owned());
        };
        if matches!(first.to_ascii_lowercase().as_str(), "off" | "none") {
            return InputAction::SetReviewer {
                enabled: false,
                worker: None,
                model: None,
            };
        }
        if first.eq_ignore_ascii_case("on") {
            return InputAction::SetReviewer {
                enabled: true,
                worker: None,
                model: None,
            };
        }
        let Ok(worker) = first.parse::<CliKind>() else {
            return InputAction::Notice(format!(
                "unknown reviewer backend '{first}'; expected off, on, claude, opencode, claude-oauth, antigravity, agy"
            ));
        };
        let model = parts.next().map(ToOwned::to_owned);
        return InputAction::SetReviewer {
            enabled: true,
            worker: Some(worker),
            model,
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/tools ") {
        let rest = rest.trim();
        if let Some(list) = rest.strip_prefix("disable ") {
            let disabled: Vec<String> = list
                .split(|c: char| c == ',' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            return InputAction::SetToolProfile {
                enabled_tools: None,
                disabled_tools: disabled,
            };
        }
        if let Some(list) = rest.strip_prefix("enable ") {
            let enabled: Vec<String> = list
                .split(|c: char| c == ',' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            return InputAction::SetToolProfile {
                enabled_tools: if enabled.is_empty() {
                    None
                } else {
                    Some(enabled)
                },
                disabled_tools: Vec::new(),
            };
        }
        return InputAction::Notice("usage: /tools <enable a,b | disable a,b | reset>".to_owned());
    }

    match trimmed {
        "/quit" | "/exit" => return InputAction::Quit,
        _ => {}
    }

    if let Some(rest) = trimmed.strip_prefix("/compact-threshold") {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return match parse_compact_threshold(rest) {
                Ok(pct) => InputAction::SetCompactThreshold(pct),
                Err(err) => InputAction::Notice(err),
            };
        }
    }

    if let Some(rest) = trimmed.strip_prefix("/compact ") {
        return match parse_compact_threshold(rest) {
            Ok(pct) => InputAction::SetCompactThreshold(pct),
            Err(_) => InputAction::Notice(
                "usage: /compact <10-95>%  (or bare /compact to compact now)".to_owned(),
            ),
        };
    }

    if let Some(rest) = trimmed
        .strip_prefix("/alpha")
        .or_else(|| trimmed.strip_prefix("/worker"))
    {
        let arg = rest.trim();
        if arg.is_empty() {
            return InputAction::Notice(format!("active backend: {default_worker}"));
        }
        return match arg.parse::<CliKind>() {
            Ok(kind) => InputAction::SetWorker(kind),
            Err(err) => InputAction::Notice(err.to_string()),
        };
    }

    if trimmed == "/rewind" || trimmed == "/rewind list" {
        return match selected_run_id {
            Some(run_id) => InputAction::RewindList {
                run_id: run_id.to_owned(),
            },
            None => InputAction::Notice("select a session to rewind".to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("/rewind ") {
        let arg = rest.trim();
        let Ok(steps) = arg.parse::<usize>() else {
            return InputAction::Notice("usage: /rewind [steps]".to_owned());
        };
        if steps == 0 {
            return InputAction::Notice("usage: /rewind [steps >= 1]".to_owned());
        }
        return match selected_run_id {
            Some(run_id) => InputAction::Rewind {
                run_id: run_id.to_owned(),
                steps,
            },
            None => InputAction::Notice("select a session to rewind".to_owned()),
        };
    }

    if trimmed == "/model" {
        return InputAction::Notice(
            "usage: /model [role] <backend> [model]  (backends: antigravity/gemini, agy, claude-oauth, claude, opencode)"
                .to_owned(),
        );
    }
    if let Some(rest) = trimmed.strip_prefix("/model ") {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.is_empty() {
            return InputAction::Notice("usage: /model [role] <backend> [model]".to_owned());
        }
        if let Ok(kind) = parts[0].parse::<CliKind>() {
            let model = if parts.len() > 1 {
                Some(parts[1..].join(" "))
            } else {
                None
            };
            return InputAction::SetRoleModel {
                role: "alpha".to_owned(),
                worker: Some(kind),
                model,
            };
        }
        if parts.len() < 2 {
            return InputAction::Notice("usage: /model [role] <backend> [model]".to_owned());
        }
        let role = dingo_core::role_id_for_name(parts[0]).to_ascii_lowercase();
        let worker = match parts[1].parse::<CliKind>() {
            Ok(k) => Some(k),
            Err(err) => return InputAction::Notice(err.to_string()),
        };
        let model = if parts.len() > 2 {
            Some(parts[2..].join(" "))
        } else {
            None
        };
        return InputAction::SetRoleModel {
            role,
            worker,
            model,
        };
    }

    if trimmed == "/compare" {
        return InputAction::Notice("usage: /compare <w1>,<w2> <prompt>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/compare ") {
        let rest = rest.trim();
        let Some((list_raw, prompt_raw)) = rest.split_once(' ') else {
            return InputAction::Notice("usage: /compare <w1>,<w2> <prompt>".to_owned());
        };
        let prompt = prompt_raw.trim();
        if prompt.is_empty() {
            return InputAction::Notice("usage: /compare <w1>,<w2> <prompt>".to_owned());
        }
        let mut workers = Vec::new();
        for tok in list_raw.split(',') {
            let t = tok.trim();
            if t.is_empty() {
                continue;
            }
            match t.parse::<CliKind>() {
                Ok(kind) => workers.push(kind),
                Err(err) => return InputAction::Notice(err.to_string()),
            }
        }
        if workers.len() < 2 {
            return InputAction::Notice(
                "provide at least 2 comma-separated backends for /compare".to_owned(),
            );
        }
        return InputAction::Compare {
            workers,
            prompt: prompt.to_owned(),
        };
    }

    if trimmed == "/mode" {
        return InputAction::Notice("usage: /mode <auto|ask|read-only>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/mode ") {
        let arg = rest.trim();
        if arg.is_empty() {
            return InputAction::Notice("usage: /mode <auto|ask|read-only>".to_owned());
        }
        return match arg.parse::<PermissionMode>() {
            Ok(mode) => InputAction::SetPermissionMode(mode),
            Err(err) => InputAction::Notice(err),
        };
    }

    if trimmed == "/skill" {
        return InputAction::Notice("usage: /skill <name> [prompt]".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/skill ") {
        let rest = rest.trim();
        if rest.is_empty() {
            return InputAction::Notice("usage: /skill <name> [prompt]".to_owned());
        }
        let mut parts = rest.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim();
        let prompt = parts.next().map(str::trim).unwrap_or("");
        if prompt.is_empty() {
            return InputAction::ShowSkill {
                name: name.to_owned(),
            };
        }
        return InputAction::RunSkill {
            name: name.to_owned(),
            prompt: prompt.to_owned(),
        };
    }

    if trimmed == "/rename" {
        return InputAction::Notice("usage: /rename <callsign>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/rename ") {
        let name = rest.trim();
        if name.is_empty() {
            return InputAction::Notice("usage: /rename <callsign>".to_owned());
        }
        return match selected_run_id {
            Some(run_id) => InputAction::Rename {
                run_id: run_id.to_owned(),
                name: name.to_owned(),
            },
            None => InputAction::Notice("select a session to rename".to_owned()),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/memory ") {
        let query = rest.trim();
        return InputAction::ListMemory {
            query: (!query.is_empty()).then(|| query.to_owned()),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/remember ") {
        let note = rest.trim();
        if note.is_empty() {
            return InputAction::Notice("usage: /remember <note>".to_owned());
        }
        return InputAction::Remember {
            note: note.to_owned(),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/goal ") {
        return match parse_goal_args(rest) {
            Ok((verify_command, allow_no_verify, max_iterations, goal)) => InputAction::RunGoal {
                goal,
                verify_command,
                allow_no_verify,
                max_iterations,
            },
            Err(err) => InputAction::Notice(err),
        };
    }

    if trimmed == "/workflow" {
        return InputAction::Notice("usage: /workflow [name] <task>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/workflow ") {
        let arg = rest.trim();
        if arg.is_empty() {
            return InputAction::Notice("usage: /workflow [name] <task>".to_owned());
        }
        if let Some((first, tail)) = arg.split_once(char::is_whitespace) {
            let tail_trimmed = tail.trim();
            if !tail_trimmed.is_empty() && load_workflow(project_root, first).is_some() {
                return InputAction::RunWorkflow {
                    workflow_name: Some(first.to_owned()),
                    task: tail_trimmed.to_owned(),
                };
            }
        }
        return InputAction::RunWorkflow {
            workflow_name: None,
            task: arg.to_owned(),
        };
    }

    if trimmed == "/search" {
        return InputAction::Notice("usage: /search <query>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/search ") {
        let query = rest.trim();
        if query.is_empty() {
            return InputAction::Notice("usage: /search <query>".to_owned());
        }
        return InputAction::Search {
            query: query.to_owned(),
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/spawn") {
        let mut task = rest.trim();
        let mut role_name = "hunter".to_owned();
        if let Some(after_flag) = task.strip_prefix("--role ") {
            let after_flag = after_flag.trim_start();
            if let Some((r, tail)) = after_flag.split_once(char::is_whitespace) {
                if r.trim().is_empty() {
                    return InputAction::Notice("usage: /spawn [--role <name>] <task>".to_owned());
                }
                role_name = dingo_core::role_id_for_name(r.trim());
                task = tail.trim();
            } else {
                return InputAction::Notice("usage: /spawn [--role <name>] <task>".to_owned());
            }
        } else if let Some(after_flag) = task.strip_prefix("--role=") {
            if let Some((r, tail)) = after_flag.split_once(char::is_whitespace) {
                if r.trim().is_empty() {
                    return InputAction::Notice("usage: /spawn [--role <name>] <task>".to_owned());
                }
                role_name = dingo_core::role_id_for_name(r.trim());
                task = tail.trim();
            } else {
                return InputAction::Notice("usage: /spawn [--role <name>] <task>".to_owned());
            }
        }
        if task.is_empty() {
            return InputAction::Notice("usage: /spawn [--role <name>] <task>".to_owned());
        }
        return InputAction::Spawn {
            parent_run_id: selected_run_id.map(str::to_owned),
            project_root: project_root.to_path_buf(),
            prompt: task.to_owned(),
            worker: default_worker,
            role_name,
        };
    }

    if trimmed == "/plan" {
        return InputAction::Notice("usage: /plan <prompt>".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/plan ") {
        let prompt = rest.trim();
        if prompt.is_empty() {
            return InputAction::Notice("usage: /plan <prompt>".to_owned());
        }
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: prompt.to_owned(),
            worker: default_worker,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        };
    }

    if let Some(rest) = trimmed.strip_prefix("/new") {
        let prompt = rest.trim();
        if prompt.is_empty() {
            return InputAction::NewDraft;
        }
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: prompt.to_owned(),
            worker: default_worker,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        };
    }

    if trimmed == "/learn" {
        return match selected_run_id {
            Some(run_id) => InputAction::Follow {
                run_id: run_id.to_owned(),
                prompt: learn_prompt(None, false),
                draft: FollowDraft::Chat,
            },
            None => InputAction::Notice("select a session to /learn".to_owned()),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("/learn ") {
        let rest = rest.trim();
        let (explore, focus) = if rest == "explore" {
            (true, None)
        } else if let Some(tail) = rest.strip_prefix("explore ") {
            let tail = tail.trim();
            (true, (!tail.is_empty()).then(|| tail.to_owned()))
        } else {
            (false, (!rest.is_empty()).then(|| rest.to_owned()))
        };
        return match selected_run_id {
            Some(run_id) => InputAction::Follow {
                run_id: run_id.to_owned(),
                prompt: learn_prompt(focus.as_deref(), explore),
                draft: FollowDraft::Chat,
            },
            None => InputAction::Notice("select a session to /learn".to_owned()),
        };
    }

    if trimmed == "/hunt" {
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: hunt_prompt(None),
            worker: default_worker,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        };
    }
    if let Some(rest) = trimmed.strip_prefix("/hunt ") {
        let target = rest.trim();
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: hunt_prompt((!target.is_empty()).then_some(target)),
            worker: default_worker,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        };
    }

    if trimmed == "/sniff" {
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: sniff_prompt(),
            worker: default_worker,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        };
    }

    if trimmed == "/track" {
        return InputAction::Notice(TRACK_USAGE.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/track ") {
        let symbol = rest.trim();
        if symbol.is_empty() {
            return InputAction::Notice(TRACK_USAGE.to_owned());
        }
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: track_prompt(symbol),
            worker: default_worker,
            parent_run_id: None,
            role_name: "scout".to_owned(),
            no_review: true,
        };
    }

    if trimmed == "/pack" {
        return InputAction::Notice(PACK_USAGE.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/pack ") {
        let task = rest.trim();
        if task.is_empty() {
            return InputAction::Notice(PACK_USAGE.to_owned());
        }
        return InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: pack_prompt(task),
            worker: default_worker,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        };
    }

    if trimmed == "/advise" || trimmed == "/get-advise" {
        return InputAction::Notice(ADVISE_USAGE.to_owned());
    }
    if let Some(rest) = trimmed
        .strip_prefix("/advise ")
        .or_else(|| trimmed.strip_prefix("/get-advise "))
    {
        return parse_advise(rest, project_root, default_worker);
    }

    match selected_run_id {
        Some(run_id) => InputAction::Follow {
            run_id: run_id.to_owned(),
            prompt: trimmed.to_owned(),
            draft: FollowDraft::Chat,
        },
        None => InputAction::Start {
            project_root: project_root.to_path_buf(),
            prompt: trimmed.to_owned(),
            worker: default_worker,
            parent_run_id: None,
            role_name: "alpha".to_owned(),
            no_review: true,
        },
    }
}

const MCP_USAGE: &str = "MCP: usage: /mcp [list | enable <name> | disable <name> | test <name> | remove <name> | add <name> <command> [args...]]";

fn parse_mcp_command(trimmed: &str) -> InputAction {
    let rest = trimmed.strip_prefix("/mcp").unwrap_or("").trim_start();
    let mut parts = rest.split_whitespace();
    let Some(subcommand) = parts.next() else {
        return InputAction::ListMcp;
    };
    match subcommand.to_ascii_lowercase().as_str() {
        "list" | "ls" => {
            if parts.next().is_some() {
                InputAction::Notice(MCP_USAGE.to_owned())
            } else {
                InputAction::ListMcp
            }
        }
        "enable" => match parts.next() {
            Some(name) if parts.next().is_none() => InputAction::McpEnable {
                name: name.to_owned(),
            },
            _ => InputAction::Notice(MCP_USAGE.to_owned()),
        },
        "disable" => match parts.next() {
            Some(name) if parts.next().is_none() => InputAction::McpDisable {
                name: name.to_owned(),
            },
            _ => InputAction::Notice(MCP_USAGE.to_owned()),
        },
        "test" => match parts.next() {
            Some(name) if parts.next().is_none() => InputAction::McpTest {
                name: name.to_owned(),
            },
            _ => InputAction::Notice(MCP_USAGE.to_owned()),
        },
        "remove" | "rm" | "delete" => match parts.next() {
            Some(name) if parts.next().is_none() => InputAction::McpRemove {
                name: name.to_owned(),
            },
            _ => InputAction::Notice(MCP_USAGE.to_owned()),
        },
        "add" => {
            let Some(name) = parts.next() else {
                return InputAction::Notice(MCP_USAGE.to_owned());
            };
            let Some(command) = parts.next() else {
                return InputAction::Notice(MCP_USAGE.to_owned());
            };
            InputAction::McpAdd {
                name: name.to_owned(),
                command: command.to_owned(),
                args: parts.map(ToOwned::to_owned).collect(),
            }
        }
        _ => InputAction::Notice(MCP_USAGE.to_owned()),
    }
}

fn parse_advise(rest: &str, project_root: &Path, default_worker: CliKind) -> InputAction {
    let arg = rest.trim();
    if arg.is_empty() {
        return InputAction::Notice(ADVISE_USAGE.to_owned());
    }
    let (first, remainder) = match arg.split_once(char::is_whitespace) {
        Some((head, tail)) => (head, tail.trim()),
        None => (arg, ""),
    };
    if let Ok(kind) = first.parse::<CliKind>() {
        if remainder.is_empty() {
            return InputAction::Notice(ADVISE_USAGE.to_owned());
        }
        return InputAction::Advise {
            project_root: project_root.to_path_buf(),
            prompt: advise_prompt(remainder),
            worker: kind,
        };
    }
    InputAction::Advise {
        project_root: project_root.to_path_buf(),
        prompt: advise_prompt(arg),
        worker: pick_adviser_backend(default_worker),
    }
}

fn parse_compact_threshold(arg: &str) -> Result<u8, String> {
    let trimmed = arg.trim();
    let numeric = trimmed.strip_suffix('%').map(str::trim).unwrap_or(trimmed);
    if numeric.is_empty() {
        return Err("usage: /compact-threshold <10-95>%".to_owned());
    }
    let pct = numeric
        .parse::<u32>()
        .map_err(|_| "usage: /compact-threshold <10-95>%".to_owned())?;
    if !(10..=95).contains(&pct) {
        return Err("auto-compact threshold must be between 10 and 95".to_owned());
    }
    Ok(pct as u8)
}

/// Splits a single input line into chained slash commands separated by `;`.
///
/// Splitting only happens when the input starts with `/`, so ordinary chat
/// messages (Rust/SQL/JS code, `/etc/hosts` paths, etc.) stay untouched.
/// Semicolons inside single or double quotes and `\;` escapes are preserved.
pub(crate) fn split_chained_commands(input: &str) -> Vec<String> {
    if !input.trim_start().starts_with('/') {
        return vec![input.to_owned()];
    }

    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if chars.peek() == Some(&';') {
                    chars.next();
                    current.push(';');
                } else {
                    current.push('\\');
                }
            }
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(ch);
            }
            ';' if !in_single && !in_double => {
                let segment = current.trim();
                if !segment.is_empty() {
                    segments.push(segment.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }

    let tail = current.trim();
    if !tail.is_empty() {
        segments.push(tail.to_owned());
    }
    segments
}

fn take_shell_like_value(s: &str) -> Result<(String, &str), String> {
    let trimmed = s.trim_start();
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let Some(end) = after_quote.find('"') else {
            return Err("unclosed quote in /goal --verify".to_owned());
        };
        return Ok((
            after_quote[..end].to_owned(),
            after_quote[end + 1..].trim_start(),
        ));
    }
    if let Some(after_quote) = trimmed.strip_prefix('\'') {
        let Some(end) = after_quote.find('\'') else {
            return Err("unclosed quote in /goal --verify".to_owned());
        };
        return Ok((
            after_quote[..end].to_owned(),
            after_quote[end + 1..].trim_start(),
        ));
    }
    if trimmed.is_empty() {
        return Err("missing value in /goal option".to_owned());
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((tok, tail)) => Ok((tok.to_owned(), tail.trim_start())),
        None => Ok((trimmed.to_owned(), "")),
    }
}

fn parse_goal_args(raw: &str) -> Result<(Option<String>, bool, Option<u32>, String), String> {
    const USAGE: &str =
        "usage: /goal [--verify \"<cmd>\" | --allow-no-verify] [--max-iter N] <objective>";
    let mut rest = raw.trim_start();
    let mut verify_command: Option<String> = None;
    let mut allow_no_verify = false;
    let mut max_iterations: Option<u32> = None;

    while rest.starts_with("--") {
        if let Some(after) = rest.strip_prefix("--verify=") {
            let (val, tail) = take_shell_like_value(after).map_err(|_| USAGE.to_owned())?;
            if val.trim().is_empty() {
                return Err(USAGE.to_owned());
            }
            verify_command = Some(val.trim().to_owned());
            rest = tail;
        } else if let Some(after) = rest.strip_prefix("--verify") {
            if after.is_empty() || !after.starts_with(char::is_whitespace) {
                break;
            }
            let (val, tail) = take_shell_like_value(after).map_err(|_| USAGE.to_owned())?;
            if val.trim().is_empty() {
                return Err(USAGE.to_owned());
            }
            verify_command = Some(val.trim().to_owned());
            rest = tail;
        } else if let Some(after) = rest.strip_prefix("--allow-no-verify") {
            if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                break;
            }
            allow_no_verify = true;
            rest = after.trim_start();
        } else if let Some(after) = rest.strip_prefix("--max-iter=") {
            let (tok, tail) = take_shell_like_value(after).map_err(|_| USAGE.to_owned())?;
            let n = tok
                .parse::<u32>()
                .ok()
                .filter(|&v| v >= 1)
                .ok_or_else(|| USAGE.to_owned())?;
            max_iterations = Some(n);
            rest = tail;
        } else if let Some(after) = rest.strip_prefix("--max-iter") {
            if after.is_empty() || !after.starts_with(char::is_whitespace) {
                break;
            }
            let (tok, tail) = take_shell_like_value(after).map_err(|_| USAGE.to_owned())?;
            let n = tok
                .parse::<u32>()
                .ok()
                .filter(|&v| v >= 1)
                .ok_or_else(|| USAGE.to_owned())?;
            max_iterations = Some(n);
            rest = tail;
        } else {
            break;
        }
    }

    let goal = rest.trim();
    if goal.is_empty() {
        return Err(USAGE.to_owned());
    }
    Ok((
        verify_command,
        allow_no_verify,
        max_iterations,
        goal.to_owned(),
    ))
}
