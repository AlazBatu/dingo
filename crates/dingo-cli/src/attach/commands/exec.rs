use super::super::*;

fn next_tui_message_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!(
        "tui-{}-{ts}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn push_system_entries(state: &mut AttachState, entries: Vec<ChatEntry>) {
    if !state.new_session_draft {
        if let Some(run_id) = state.selected_run_id() {
            state.buffers.entry(run_id).or_default().extend(entries);
            state.auto_scroll = true;
            return;
        }
    }
    state.draft_entries.extend(entries);
    state.auto_scroll = true;
}

fn mcp_servers_for_listing(
    project_root: &Path,
) -> std::collections::BTreeMap<String, dingo_core::mcp::McpServerConfig> {
    let mut servers = discover_mcp_servers(project_root);
    if let Ok(project) = dingo_core::mcp::list_project_servers(project_root) {
        for (name, cfg) in project {
            servers.insert(name, cfg);
        }
    }
    servers
}

fn mcp_report(state: &mut AttachState, tag: StatusTag, message: String) {
    state.banner = Some(message.clone());
    push_system_entries(state, vec![ChatEntry::Status { tag, text: message }]);
}

pub(crate) fn execute_input_action(
    action: InputAction,
    state: &mut AttachState,
    writer: &mut LocalStream,
) -> bool {
    // Never let edits to the selected session leak into daemon-wide role defaults.
    if !state.new_session_draft {
        if let Some(run) = state.selected_run() {
            let run_id = run.id.clone();
            let current_worker = run.worker;
            let request = match &action {
                InputAction::SetRoleModel {
                    role,
                    worker,
                    model,
                } if dingo_core::role_id_for_name(role)
                    == dingo_core::role_id_for_name(&run.role_name) =>
                {
                    Some(ClientRequest::SetRunModel {
                        run_id,
                        worker: worker.unwrap_or(current_worker),
                        model: model.clone(),
                    })
                }
                InputAction::SetWorker(worker) => Some(ClientRequest::SetRunModel {
                    run_id,
                    worker: *worker,
                    model: None,
                }),
                InputAction::SetEffort { effort, role }
                    if role.as_deref().map_or(true, |r| {
                        dingo_core::role_id_for_name(r)
                            == dingo_core::role_id_for_name(&run.role_name)
                    }) =>
                {
                    Some(ClientRequest::SetRunEffort {
                        run_id,
                        effort: *effort,
                    })
                }
                _ => None,
            };
            if let Some(request) = request {
                if state.send_or_warn(writer, &request) {
                    state.banner = Some("Session settings requested for next turn".to_owned());
                }
                return false;
            }
        }
    }
    match action {
        InputAction::Ignore => {}
        InputAction::ShowApiKeys => {
            const PROVIDERS: &[(&str, &str)] = &[
                ("anthropic", "ANTHROPIC_API_KEY"),
                ("refuseless", "REFUSELESS_API_KEY"),
                ("openai", "OPENAI_API_KEY"),
                ("openrouter", "OPENROUTER_API_KEY"),
                ("deepseek", "DEEPSEEK_API_KEY"),
            ];
            let mut lines = vec![format!(
                "Provider API keys (env first, then {}):",
                dingo_core::providers::key_store_name()
            )];
            for (name, env_var) in PROVIDERS {
                let in_env = std::env::var(env_var)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty());
                let stored = dingo_core::providers::read_provider_api_key(name).is_some();
                let status = match (in_env, stored) {
                    (true, true) => "env + stored (env takes precedence)",
                    (true, false) => "env",
                    (false, true) => "stored",
                    (false, false) => "not set",
                };
                lines.push(format!("  - {name:<11} {status}  ({env_var})"));
            }
            lines.push("Usage: /key <provider> <api-key>  |  /key <provider> clear".to_owned());
            lines.push(
                "Interactive: /login (aliases /auth, /providers) for adapter status & sign-in"
                    .to_owned(),
            );
            push_system_entries(
                state,
                vec![ChatEntry::AgentText {
                    role: "system".to_owned(),
                    text: lines.join("\n"),
                }],
            );
            state.banner = Some("API key status shown in chat".to_owned());
        }
        InputAction::OpenLoginModal => open_login_modal(state),
        InputAction::SetApiKey { provider, api_key } => {
            match dingo_core::providers::write_provider_api_key(&provider, &api_key) {
                Ok(()) => {
                    let msg = format!(
                        "Saved {provider} API key to {} (use `/model {provider}` to switch)",
                        dingo_core::providers::key_store_name()
                    );
                    push_system_entries(
                        state,
                        vec![ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: msg.clone(),
                        }],
                    );
                    state.banner = Some(msg);
                }
                Err(err) => {
                    let msg = format!("Failed to save {provider} key: {err}");
                    push_system_entries(
                        state,
                        vec![ChatEntry::Status {
                            tag: StatusTag::Error,
                            text: msg.clone(),
                        }],
                    );
                    state.banner = Some(msg);
                }
            }
        }
        InputAction::ClearApiKey { provider } => {
            match dingo_core::providers::delete_provider_api_key(&provider) {
                Ok(()) => {
                    let msg = format!("Removed the stored {provider} API key");
                    push_system_entries(
                        state,
                        vec![ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: msg.clone(),
                        }],
                    );
                    state.banner = Some(msg);
                }
                Err(err) => {
                    let msg = format!("Failed to remove {provider} key: {err}");
                    push_system_entries(
                        state,
                        vec![ChatEntry::Status {
                            tag: StatusTag::Error,
                            text: msg.clone(),
                        }],
                    );
                    state.banner = Some(msg);
                }
            }
        }
        InputAction::NewDraft => state.open_new_session_draft(),
        InputAction::ToggleDiff => trigger_diff_toggle(state, writer),
        InputAction::ToggleCommits => trigger_commits_toggle(state, writer),
        InputAction::SetEffort { effort, role } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::SetEffort {
                    effort,
                    role: role.clone(),
                },
            ) {
                let label = effort.map(|e| e.as_str()).unwrap_or("default");
                match role {
                    Some(role) => {
                        let role = dingo_core::role_display_name(&role);
                        state.banner = Some(format!("Effort for {role} set to {label}"));
                    }
                    None => {
                        state.effort = effort;
                        state.banner = Some(format!("Effort set to {label}"));
                    }
                }
            }
        }
        InputAction::ExportReplay { path } => {
            let Some(run_id) = state.selected_run_id() else {
                state.banner = Some("Select a session to export".to_owned());
                return false;
            };
            let Some(ref data_dir) = state.data_dir else {
                state.banner = Some("Cannot export: data_dir unavailable".to_owned());
                return false;
            };
            match dingo_core::store::SqliteStore::open(&data_dir.join("state.db"))
                .map_err(|e| e.to_string())
                .and_then(|store| dingo_core::replay::build_replay_timeline(&store, &run_id))
            {
                Ok(timeline) => {
                    let target = path.unwrap_or_else(|| {
                        state
                            .project_root
                            .join(format!("replay-{}.md", short_id(&timeline.run_id)))
                    });
                    let is_json = target
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
                    let content = if is_json {
                        serde_json::to_string_pretty(&timeline).unwrap_or_default()
                    } else {
                        dingo_core::replay::format_replay_markdown(&timeline)
                    };
                    match fs::write(&target, content) {
                        Ok(()) => {
                            state.banner = Some(format!(
                                "Exported {} replay to {}",
                                timeline.callsign,
                                target.display()
                            ));
                        }
                        Err(err) => {
                            state.banner = Some(format!("Export failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    state.banner = Some(format!("Replay failed: {err}"));
                }
            }
        }
        InputAction::RunDoctor => {
            let Some(ref data_dir) = state.data_dir else {
                state.banner = Some("Doctor unavailable: data_dir missing".to_owned());
                return false;
            };
            let report = dingo_core::doctor::run_doctor(
                &state.project_root,
                data_dir,
                crate::is_daemon_stale(data_dir),
            );
            let text = dingo_core::doctor::format_doctor_report(&report);
            push_system_entries(
                state,
                vec![ChatEntry::AgentText {
                    role: "system".to_owned(),
                    text,
                }],
            );
            state.banner = Some(if report.ok {
                "Doctor: OK".to_owned()
            } else {
                "Doctor: FAILED (see chat)".to_owned()
            });
        }
        InputAction::OpenWeb { port, open_browser } => {
            let Some(ref data_dir) = state.data_dir else {
                state.banner = Some("Web UI unavailable: data_dir missing".to_owned());
                return false;
            };
            match crate::web::ensure_background_server(data_dir, port) {
                Ok((addr, started_now)) => {
                    let status = if started_now { "started" } else { "running" };
                    let mut note = format!("Web UI {status} on {addr}");
                    if open_browser {
                        if let Err(err) = crate::web::open_background_link(data_dir) {
                            note = format!("{note}, but {err}");
                        }
                    }
                    if let Some(link) = crate::web::background_link() {
                        let hint = if open_browser {
                            "If the browser did not open Dingo, use this private link"
                        } else {
                            "Private link"
                        };
                        push_system_entries(
                            state,
                            vec![ChatEntry::AgentText {
                                role: "system".to_owned(),
                                text: format!("{note}\n\n{hint}, only for you: {link}"),
                            }],
                        );
                    }
                    state.banner = Some(note);
                }
                Err(err) => {
                    state.banner = Some(format!("Web UI failed: {err}"));
                }
            }
        }
        InputAction::StopWeb => {
            state.banner = Some(match crate::web::stop_background_server() {
                Ok(true) => "Web UI stopped".to_owned(),
                Ok(false) => "Web UI not running".to_owned(),
                Err(err) => format!("Web UI stop failed: {err}"),
            });
        }
        InputAction::ShowReplay => {
            let (Some(run_id), Some(ref data_dir)) = (state.selected_run_id(), &state.data_dir)
            else {
                state.banner = Some("Select a session to replay".to_owned());
                return false;
            };
            match dingo_core::store::SqliteStore::open(&data_dir.join("state.db"))
                .map_err(|e| e.to_string())
                .and_then(|store| dingo_core::replay::build_replay_timeline(&store, &run_id))
            {
                Ok(timeline) => {
                    let text = dingo_core::replay::format_replay_terminal(&timeline);
                    state
                        .buffers
                        .entry(run_id)
                        .or_default()
                        .push(ChatEntry::AgentText {
                            role: "system".to_owned(),
                            text,
                        });
                    state.auto_scroll = true;
                    state.banner = Some(format!("Replayed {}", timeline.callsign));
                }
                Err(err) => {
                    state.banner = Some(format!("Replay failed: {err}"));
                }
            }
        }
        InputAction::RetryRun => {
            let Some(run) = state.selected_run().cloned() else {
                state.banner = Some("Select a session to retry".to_owned());
                return false;
            };
            if state.active_run_ids.contains(&run.id) {
                state.banner = Some("Session is already running".to_owned());
                return false;
            }
            if state.send_or_warn(
                writer,
                &ClientRequest::Follow {
                    run_id: run.id.clone(),
                    prompt: run.prompt.clone(),
                    no_review: matches!(
                        dingo_core::role_id_for_name(&run.role_name).as_str(),
                        "alpha" | "scout"
                    ),
                },
            ) {
                state.banner = Some(format!("Retrying {}...", run.display_name()));
            }
        }
        InputAction::SetReviewer {
            enabled,
            worker,
            model,
        } => {
            if state.send_or_warn(writer, &ClientRequest::SetReviewerEnabled { enabled }) {
                if enabled && (worker.is_some() || model.is_some()) {
                    let _ = state.send_or_warn(
                        writer,
                        &ClientRequest::SetRoleModel {
                            role: "watchdog".to_owned(),
                            worker,
                            model: model.clone(),
                        },
                    );
                }
                state.banner = Some(if !enabled {
                    "Watchdog disabled for daemon runs".to_owned()
                } else if let Some(w) = worker {
                    match model {
                        Some(m) => format!("Watchdog enabled: {w} / {m}"),
                        None => format!("Watchdog enabled: {w}"),
                    }
                } else {
                    "Watchdog enabled".to_owned()
                });
            }
        }
        InputAction::SetToolProfile {
            enabled_tools,
            disabled_tools,
        } => {
            let summary = if let Some(ref en) = enabled_tools {
                format!("Tool profile: allow only [{}]", en.join(", "))
            } else if !disabled_tools.is_empty() {
                format!("Tool profile: disabled [{}]", disabled_tools.join(", "))
            } else {
                "Tool profile reset to defaults".to_owned()
            };
            if state.send_or_warn(
                writer,
                &ClientRequest::SetToolProfile {
                    enabled_tools,
                    disabled_tools,
                },
            ) {
                state.banner = Some(summary);
            }
        }
        InputAction::ConfirmMerge { squash } => trigger_merge_confirm(state, squash),
        InputAction::ConfirmDelete => trigger_delete_confirm(state),
        InputAction::MergeQueue { squash } => {
            if state.send_or_warn(writer, &ClientRequest::MergeQueue { squash }) {
                state.banner = Some("Processing merge queue...".to_owned());
            }
        }
        InputAction::CycleFilter => {
            state.role_filter = state.role_filter.next();
            state.auto_scroll = true;
        }
        InputAction::Quit => return true,
        InputAction::Notice(msg) => {
            state.banner = Some(msg);
        }
        InputAction::SetWorker(kind) => {
            state.default_worker = kind;
            state.worker_override = Some(kind);
            state.role_models.remove("alpha");
            state.role_models.remove("orchestrator");
            state.banner = Some(format!("Default backend set to {kind}"));
        }
        InputAction::Start {
            project_root,
            prompt,
            worker,
            parent_run_id,
            role_name,
            no_review,
        } => {
            let effective_worker = if state
                .role_models
                .contains_key(&role_name.to_ascii_lowercase())
            {
                None
            } else {
                state.worker_override
            };
            let shown_worker = effective_worker
                .or_else(|| {
                    state
                        .role_models
                        .get(&role_name.to_ascii_lowercase())
                        .and_then(|(w, _)| *w)
                })
                .unwrap_or(worker);
            let (expanded_prompt, attached) = expand_prompt_references(&project_root, &prompt);
            if state.send_or_warn(
                writer,
                &ClientRequest::Start {
                    bot_id: None,
                    trigger: None,
                    project_root,
                    prompt: expanded_prompt,
                    worker: effective_worker,
                    reviewer: None,
                    no_review,
                    auto_merge: false,
                    parent_run_id,
                    role_name: Some(role_name.clone()),
                    isolated_worktree: false,
                    model: None,
                    effort: None,
                    soul: None,
                },
            ) {
                state.new_session_draft = false;
                state.draft_entries.clear();
                if attached.is_empty() {
                    let display = dingo_core::role_display_name(&role_name);
                    state.banner = Some(format!("Started {display} ({shown_worker})"));
                } else {
                    let display = dingo_core::role_display_name(&role_name);
                    state.banner = Some(format!(
                        "Started {display} ({shown_worker}) · attached {}",
                        attached.join(", ")
                    ));
                }
            } else {
                state.prompt_send_failed = true;
            }
        }
        InputAction::Spawn {
            parent_run_id,
            project_root,
            prompt,
            worker,
            role_name,
        } => {
            let effective_worker = if state
                .role_models
                .contains_key(&role_name.to_ascii_lowercase())
            {
                None
            } else {
                state.worker_override
            };
            let shown_worker = effective_worker
                .or_else(|| {
                    state
                        .role_models
                        .get(&role_name.to_ascii_lowercase())
                        .and_then(|(w, _)| *w)
                })
                .unwrap_or(worker);
            let (expanded_prompt, attached) = expand_prompt_references(&project_root, &prompt);
            if state.send_or_warn(
                writer,
                &ClientRequest::Start {
                    bot_id: None,
                    trigger: None,
                    project_root,
                    prompt: expanded_prompt,
                    worker: effective_worker,
                    reviewer: None,
                    no_review: false,
                    auto_merge: false,
                    parent_run_id: parent_run_id.clone(),
                    role_name: Some(role_name.clone()),
                    isolated_worktree: false,
                    model: None,
                    effort: None,
                    soul: None,
                },
            ) {
                let via = parent_run_id.as_deref().map(short_id).unwrap_or("root");
                let role_display = dingo_core::role_display_name(&role_name);
                if attached.is_empty() {
                    state.banner = Some(format!(
                        "Spawned {role_display} under {via} ({shown_worker})"
                    ));
                } else {
                    state.banner = Some(format!(
                        "Spawned {role_display} under {via} ({shown_worker}) · attached {}",
                        attached.join(", ")
                    ));
                }
            } else {
                state.prompt_send_failed = true;
            }
        }
        InputAction::Reload => match ProjectConfig::load_from_dir(&state.project_root) {
            Ok(_) => {
                let roles = discover_roles(&state.project_root);
                let skills = discover_skills(&state.project_root);
                state.skills = skills;
                let mcp = mcp_servers_for_listing(&state.project_root);
                mcp_report(
                    state,
                    StatusTag::Info,
                    format!(
                        "Reloaded: {} roles, {} skills, {} MCP servers",
                        roles.len(),
                        state.skills.len(),
                        mcp.len()
                    ),
                );
            }
            Err(err) => mcp_report(
                state,
                StatusTag::Error,
                format!("Reload failed: project config error: {err}"),
            ),
        },
        InputAction::ListRoles => {
            let roles = discover_roles(&state.project_root);
            let mut names: Vec<String> = roles.iter().map(|r| r.name.clone()).collect();
            if names.is_empty() {
                state.banner = Some(
                    "Built-in roles: Alpha, Hunter, Scout, Watchdog (no custom .dingo/roles/*.md)"
                        .to_owned(),
                );
            } else {
                names.sort();
                state.banner = Some(format!(
                    "Roles ({} custom + built-ins): {}",
                    roles.len(),
                    names
                        .iter()
                        .map(|name| dingo_core::role_display_name(name))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if let Some(run_id) = state.selected_run_id() {
                let entries = state.buffers.entry(run_id).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: "built-in roles: Alpha, Hunter, Scout, Watchdog".to_owned(),
                });
                for role in roles {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!(
                            "{} — {}",
                            dingo_core::role_display_name(&role.name),
                            role.description
                        ),
                    });
                }
                state.auto_scroll = true;
            }
        }
        InputAction::Rename { run_id, name } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::Rename {
                    run_id: run_id.clone(),
                    name: name.clone(),
                },
            ) {
                state.banner = Some(format!(
                    "Renaming {} -> {name}...",
                    state.run_label(&run_id)
                ));
            }
        }
        InputAction::ToggleSubagentPane => state.toggle_subagent_pane(),
        InputAction::ToggleSidebar => state.toggle_sidebar(),
        InputAction::ToggleAllProjects => state.toggle_all_projects(writer),
        InputAction::ShowHelp => {
            let help_lines = [
            "Slash commands:",
            "  /goal [--verify \"<cmd>\" | --allow-no-verify] [--max-iter N] <objective>  Autonomous verification loop",
            "  /todos | /quota [refresh]                          Checklist & provider quotas",
            "  /theme [name] | /color [name]                        Switch TUI accent theme (saved)",
            "  /tasks | /context | /usage [session|project|today]   Subagents+todos, context budget, local usage",
            "  /memory [query] | /remember <note> | /handoff        Persistent memory & handoff",
            "  /docs check | /docs resolve                          Verify wiki links, gate & taxonomy",
            "  /new <prompt> | /plan <prompt> | /spawn [--role r]   Start or delegate runs",
            "  /hunt [target] | /sniff | /track <symbol|error>       Read-only bug/smell/call-tree scans",
            "  /pack <task> | /advise [backend] <question>            Parallel pack & read-only second opinion",
            "  /workflow [name] <task> | /workflows | /roles        Multi-step DAG pipelines & roles",
            "  /fork | /search <q> | /compact | /rewind [n]         Session history & context tools (/rewind lists checkpoints)",
            "  /compact-threshold <10-95>% | /compact <N>%           Set auto-compact threshold",
            "  /copy | /copy all                                    Copy latest response / full chat",
            "  /paste                                               Attach clipboard image (PNG/JPEG) to prompt",
            "  /rename <name> | /diff | /merge [squash] | /delete | /cancel   Worktree & run controls",
            "  /alpha <cli> | /model <role> <cli> [model]                    Switch backend/model routing",
            "  /login | /auth | /providers                                    Connections: adapter status, sign in, API keys",
            "  /key <provider> <api-key> | /key <provider> clear             Keys: anthropic, openai, openrouter, deepseek, refuseless",
            "  /skills | /skill <name> | /learn [focus] | /learn explore      Inspect, extract, or explore skills (learn_skill)",
            "  /reload                                                       Reload project config, roles, skills, and MCP servers",
            "  /quit                                                        Exit",
            "  /mcp | /mcp enable|disable|test|remove <name> | /mcp add <name> <cmd> [args...]  Manage MCP servers",
            "Shortcuts: Tab (switch pane)  Ctrl+G (map)  Ctrl+O (sidebar)  Ctrl+D (diff)  Ctrl+V (paste image)  Ctrl+C (cancel)  Ctrl+S (select)  Ctrl+Q (quit)  PgUp/PgDn (scroll)  End (empty input: live · with text: line end)  ↑/↓ (history)",
            "Mouse: wheel (scroll pane under cursor: Sessions selection ↑/↓ 3 rows, chat/subagent transcript; wheel up pauses live, reaching the bottom resumes)  click (Sessions row: select, project header: fold, message box: focus)  Ctrl+S (select mode turns mouse capture off for native text selection)",
            "Input editing: ←/→ (char)  Home/End or Ctrl+A/E (line start/end)  Alt+←/→ (word)  Delete (forward)  Ctrl+W (delete word)  Ctrl+U (delete to start)  ↑/↓ (wrapped lines, else history)",
            "Sessions pane: ↑/↓ or j/k (select)  →/l (open subagents, then step in)  ←/h (close, then jump to parent)  Space (open/close)  p (project group)  P (expand all groups)  O (expand next group)  mouse wheel/click (select), click a group header (fold)",
            "               / (search fields + event text; ←/→/Home/End/Alt+←/→/Delete/Ctrl+W/Ctrl+U edit, Enter keeps the filter, Esc clears)  a (all projects/cwd)  d (diff)  m (merge)  x (delete)  g (subagent map)  [ (sidebar)  i/Enter (chat)",
            "Subagent pane: map: ↑/↓ (node)  Enter (open chat) | chat: type + Enter (message that subagent)  ←/→/Home/End/Alt+←/→/Delete/Ctrl+W/Ctrl+U (edit)  End (empty input: live · with text: line end)  Esc (clear text, then back to map)  ↑/↓/PgUp/PgDn (scroll, or wrapped lines while editing)",
        ];
            state.banner = Some(
                "Help printed to chat (/goal, /todos, /new, /spawn, /workflow, /merge)".to_owned(),
            );
            if let Some(run_id) = state.selected_run_id() {
                let entries = state.buffers.entry(run_id).or_default();
                for line in help_lines {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: line.to_owned(),
                    });
                }
                state.auto_scroll = true;
            }
        }
        InputAction::ListTodos => {
            if let Some(run_id) = state.selected_run_id() {
                if state.send_or_warn(writer, &ClientRequest::GetTodos { run_id }) {
                    state.banner = Some("Loading session checklist...".to_owned());
                }
            } else {
                state.banner = Some("Select a session to view /todos".to_owned());
            }
        }
        InputAction::ListThemes => {
            state.banner = Some(format!(
                "Theme: {} (use /theme <name> to switch)",
                super::super::theme::current().name()
            ));
            if let Some(run_id) = state.selected_run_id() {
                let entries = state.buffers.entry(run_id).or_default();
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: "Themes:".to_owned(),
                });
                for line in super::super::theme::theme_lines() {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: line,
                    });
                }
                state.auto_scroll = true;
            }
        }
        InputAction::SetTheme(theme) => {
            super::super::theme::set_current(theme);
            if let Some(ref data_dir) = state.data_dir {
                super::super::theme::save_theme(data_dir, theme);
            }
            state.dirty = true;
            state.banner = Some(format!("Theme set to {}", theme.name()));
        }
        InputAction::ShowTasks => show_tasks(state, writer),
        InputAction::ShowContext => show_context(state),
        InputAction::ShowUsage { scope } => {
            let run_id = state.selected_run_id();
            if scope == dingo_core::store::UsageScope::Session && run_id.is_none() {
                state.banner = Some("Select a session to view /usage session".to_owned());
            } else if state.send_or_warn(
                writer,
                &ClientRequest::GetUsage {
                    scope,
                    run_id,
                    project_root: state.project_root.clone(),
                },
            ) {
                state.banner = Some(format!("Loading {} usage...", scope.as_str()));
            }
        }
        InputAction::RunGoal {
            goal,
            verify_command,
            allow_no_verify,
            max_iterations,
        } => {
            let parent_run_id = state.selected_run_id();
            let (expanded_goal, _) = expand_prompt_references(&state.project_root, &goal);
            if state.send_or_warn(
                writer,
                &ClientRequest::RunGoal {
                    project_root: state.project_root.clone(),
                    goal: expanded_goal,
                    verify_command,
                    allow_no_verify,
                    max_iterations,
                    parent_run_id,
                    worker: state.worker_override,
                    model: None,
                },
            ) {
                state.subagent_pane_override = Some(true);
                state.subagent_view = SubagentViewMode::Graph;
                state.banner = Some("Autonomous goal loop started...".to_owned());
            } else {
                state.prompt_send_failed = true;
            }
        }
        InputAction::ListMemory { query } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::SearchMemory {
                    project_root: state.project_root.clone(),
                    query,
                    kind: None,
                    limit: Some(15),
                },
            ) {
                state.banner = Some("Loading project memories...".to_owned());
            }
        }
        InputAction::Remember { note } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::AddMemory {
                    project_root: state.project_root.clone(),
                    run_id: state.selected_run_id(),
                    kind: MemoryKind::Observation,
                    title: note.clone(),
                    body: note,
                    tags: vec!["manual".to_owned()],
                    pinned: false,
                },
            ) {
                state.banner = Some("Saving note to project memory...".to_owned());
            }
        }
        InputAction::Handoff => {
            if let Some(run_id) = state.selected_run_id() {
                if state.send_or_warn(writer, &ClientRequest::CaptureHandoff { run_id }) {
                    state.banner = Some("Capturing session handoff...".to_owned());
                }
            } else {
                state.banner = Some("Select a session to capture /handoff".to_owned());
            }
        }
        InputAction::DocsCheck => match check_project_docs(&state.project_root, None) {
            Ok(report) => {
                let pending_code = load_docs_gate(&state.project_root)
                    .map(|g| g.changed_code_files.len())
                    .unwrap_or(0);
                let gate_suffix = if pending_code > 0 {
                    format!(", {pending_code} pending code file(s)")
                } else {
                    String::new()
                };
                let summary = format!(
                    "Docs check ({} pages): {} broken, {} orphan(s), {} warning(s){gate_suffix}",
                    report.page_count,
                    report.broken_links.len(),
                    report.orphan_pages.len(),
                    report.taxonomy_warnings.len()
                );
                state.banner = Some(summary.clone());
                if let Some(run_id) = state.selected_run_id() {
                    let buf = state.buffers.entry(run_id).or_default();
                    buf.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: summary,
                    });
                    for item in report
                        .broken_links
                        .into_iter()
                        .chain(report.orphan_pages)
                        .chain(report.taxonomy_warnings)
                        .take(12)
                    {
                        buf.push(ChatEntry::Status {
                            tag: StatusTag::Error,
                            text: format!("  {item}"),
                        });
                    }
                    state.auto_scroll = true;
                }
            }
            Err(err) => {
                state.banner = Some(err);
            }
        },
        InputAction::DocsResolve => match resolve_docs_gate(&state.project_root) {
            Ok(cleared) => {
                let msg = if cleared {
                    "Resolved pending docs gate (.dingo/docs-gate.json)."
                } else {
                    "No pending docs gate found."
                };
                state.banner = Some(msg.to_owned());
                if let Some(run_id) = state.selected_run_id() {
                    state
                        .buffers
                        .entry(run_id)
                        .or_default()
                        .push(ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: msg.to_owned(),
                        });
                    state.auto_scroll = true;
                }
            }
            Err(err) => {
                state.banner = Some(err);
            }
        },
        InputAction::ShowQuota { refresh } => {
            state.quota_display_pending = true;
            if state.send_or_warn(writer, &ClientRequest::GetQuota { refresh }) {
                state.banner = Some(if refresh {
                    "Refreshing live provider quotas & models...".to_owned()
                } else {
                    "Loading provider quotas & models...".to_owned()
                });
            } else {
                state.quota_display_pending = false;
            }
        }
        InputAction::ListWorkflows => {
            let workflows = discover_workflows(&state.project_root);
            let default_wf = ProjectConfig::load_from_dir(&state.project_root)
                .ok()
                .flatten()
                .unwrap_or_default()
                .default_workflow_name()
                .to_owned();
            let names: Vec<String> = workflows.iter().map(|w| w.name.clone()).collect();
            state.banner = Some(format!(
                "Workflows (default={default_wf}): {}",
                names.join(", ")
            ));
            if let Some(run_id) = state.selected_run_id() {
                let entries = state.buffers.entry(run_id).or_default();
                for wf in workflows {
                    let star = if wf.name.eq_ignore_ascii_case(&default_wf) {
                        " (default)"
                    } else {
                        ""
                    };
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!(
                            "{}{} [{}]: {} — {}",
                            wf.name,
                            star,
                            wf.source,
                            wf.steps.join(" -> "),
                            wf.description
                        ),
                    });
                }
                state.auto_scroll = true;
            }
        }
        InputAction::RunWorkflow {
            workflow_name,
            task,
        } => {
            let parent_run_id = state.selected_run_id();
            let (expanded_task, _) = expand_prompt_references(&state.project_root, &task);
            let label = workflow_name
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            if state.send_or_warn(
                writer,
                &ClientRequest::RunWorkflow {
                    project_root: state.project_root.clone(),
                    workflow_name,
                    task: expanded_task,
                    parent_run_id,
                },
            ) {
                state.subagent_pane_override = Some(true);
                state.subagent_view = SubagentViewMode::Graph;
                state.banner = Some(format!("Running workflow '{label}'..."));
            }
        }
        InputAction::Fork { run_id } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::Fork {
                    run_id: run_id.clone(),
                },
            ) {
                state.banner = Some(format!("Forking {}...", short_id(&run_id)));
            }
        }
        InputAction::Search { query } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::Search {
                    query: query.clone(),
                    limit: Some(15),
                },
            ) {
                state.banner = Some(format!("Searching '{query}'..."));
            }
        }
        InputAction::Compact { run_id } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::Compact {
                    run_id: run_id.clone(),
                },
            ) {
                state.banner = Some(format!("Compacting {}...", short_id(&run_id)));
            }
        }
        InputAction::SetCompactThreshold(pct) => {
            if state.send_or_warn(
                writer,
                &ClientRequest::SetCompactThreshold { threshold_pct: pct },
            ) {
                state.banner = Some(format!("Auto-compact threshold set to {pct}%"));
            }
        }
        InputAction::Copy { all } => match state.selected_run_id() {
            Some(run_id) => {
                let entries = state.buffers.get(&run_id).map(Vec::as_slice).unwrap_or(&[]);
                let text = extract_plain_transcript(entries, !all);
                if text.trim().is_empty() {
                    state.banner = Some("Nothing to copy".to_owned());
                } else {
                    let chars = text.chars().count();
                    match copy_to_clipboard(&text) {
                        Ok(method) => {
                            state.banner = Some(format!("Copied {chars} chars via {method}"));
                        }
                        Err(err) => {
                            state.banner = Some(format!("Copy failed: {err}"));
                        }
                    }
                }
            }
            None => {
                state.banner = Some("select a session to copy".to_owned());
            }
        },
        InputAction::PasteImage => {
            if !trigger_paste_image(state) {
                state.banner = Some("no image on clipboard".to_owned());
            }
        }
        InputAction::ShowSkill { name } => match load_skill(&state.project_root, &name) {
            Some(skill) => {
                state.banner = Some(format!("Skill '{}' ({})", skill.name, skill.path.display()));
                push_system_entries(
                    state,
                    vec![
                        ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!("skill {}: {}", skill.name, skill.description),
                        },
                        ChatEntry::AgentText {
                            role: "system".to_owned(),
                            text: skill.body,
                        },
                    ],
                );
            }
            None => {
                state.banner = Some(format!("Skill '{name}' not found"));
            }
        },
        InputAction::RunSkill { name, prompt } => match load_skill(&state.project_root, &name) {
            Some(skill) => {
                let raw_with_skill = format!("${} {}", skill.name, prompt);
                let (expanded_prompt, attached) =
                    expand_prompt_references(&state.project_root, &raw_with_skill);
                if !state.new_session_draft {
                    if let Some(run_id) = state.selected_run_id() {
                        let is_direct = state.selected_run().is_some_and(|r| {
                            matches!(
                                dingo_core::role_id_for_name(&r.role_name).as_str(),
                                "alpha" | "scout"
                            )
                        });
                        let message_id = next_tui_message_id();
                        if state.send_or_warn(
                            writer,
                            &ClientRequest::FollowOnce {
                                run_id: run_id.clone(),
                                message_id,
                                prompt: expanded_prompt,
                                no_review: is_direct,
                            },
                        ) {
                            let entries = state.buffers.entry(run_id.clone()).or_default();
                            entries
                                .push(ChatEntry::User(format!("/skill {} {}", skill.name, prompt)));
                            if !attached.is_empty() {
                                entries.push(ChatEntry::Status {
                                    tag: StatusTag::Info,
                                    text: format!("attached {}", attached.join(", ")),
                                });
                            }
                            state.auto_scroll = true;
                            state.banner = Some(format!(
                                "Sent with ${} to {}",
                                skill.name,
                                short_id(&run_id)
                            ));
                            state.transcript_version = state.transcript_version.wrapping_add(1);
                            state.enforce_buffers();
                            state.dirty = true;
                        }
                        return false;
                    }
                }
                let effective_worker = if state.role_models.contains_key("alpha")
                    || state.role_models.contains_key("orchestrator")
                {
                    None
                } else {
                    state.worker_override
                };
                if state.send_or_warn(
                    writer,
                    &ClientRequest::Start {
                        bot_id: None,
                        trigger: None,
                        project_root: state.project_root.clone(),
                        prompt: expanded_prompt,
                        worker: effective_worker,
                        reviewer: None,
                        no_review: true,
                        auto_merge: false,
                        parent_run_id: None,
                        role_name: Some("alpha".to_owned()),
                        isolated_worktree: false,
                        model: None,
                        effort: None,
                        soul: None,
                    },
                ) {
                    state.new_session_draft = false;
                    state.draft_entries.clear();
                    state.banner =
                        Some(format!("Started Alpha · attached {}", attached.join(", ")));
                }
            }
            None => {
                state.banner = Some(format!("Skill '{name}' not found"));
            }
        },
        InputAction::ListSkills => {
            let skills = discover_skills(&state.project_root);
            state.skills = skills.clone();
            if skills.is_empty() {
                state.banner = Some("No skills found".to_owned());
            } else {
                state.banner = Some(format!(
                    "Skills ({}) — use $name or /skill <name> <prompt>",
                    skills.len()
                ));
                let mut entries = Vec::with_capacity(skills.len() + 1);
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Info,
                    text: format!(
                        "Discovered {} skill(s) (type $name or /skill <name> <prompt>):",
                        skills.len()
                    ),
                });
                for skill in skills {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!("  ${} — {}", skill.name, skill.description),
                    });
                }
                push_system_entries(state, entries);
            }
        }
        InputAction::Cancel { run_id } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::Cancel {
                    run_id: run_id.clone(),
                },
            ) {
                state.banner = Some(format!("Cancelling {}...", short_id(&run_id)));
            }
        }
        InputAction::SetPermissionMode(mode) => {
            if state.send_or_warn(writer, &ClientRequest::SetPermissionMode { mode }) {
                state.permission_mode = mode;
                state.banner = Some(format!("Permission mode set to {mode}"));
            }
        }
        InputAction::SetRoleModel {
            role,
            worker,
            model,
        } => {
            if state.send_or_warn(
                writer,
                &ClientRequest::SetRoleModel {
                    role: role.clone(),
                    worker,
                    model: model.clone(),
                },
            ) {
                let role_key = dingo_core::role_id_for_name(&role).to_ascii_lowercase();
                state
                    .role_models
                    .insert(role_key.clone(), (worker, model.clone()));
                if role_key == "alpha" {
                    if let Some(w) = worker {
                        state.default_worker = w;
                        state.worker_override = None;
                    }
                }
                let w_lbl = worker
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| "default".to_owned());
                let m_lbl = model.as_deref().unwrap_or("auto");
                let role = dingo_core::role_display_name(&role);
                state.banner = Some(format!("Set role '{role}' -> {w_lbl} ({m_lbl})"));
            }
        }
        InputAction::RewindList { run_id } => {
            if state.send_or_warn(writer, &ClientRequest::ListCheckpoints { run_id }) {
                state.banner = Some("Loading checkpoints...".to_owned());
            }
        }
        InputAction::Rewind { run_id, steps } => {
            if state.active_run_ids.contains(&run_id) {
                state.banner = Some(format!(
                    "Run {} is active; cancel it (Ctrl+C or /cancel) before rewinding",
                    short_id(&run_id)
                ));
            } else {
                state.confirm_rewind = Some((run_id, steps));
            }
        }
        InputAction::Compare { workers, prompt } => {
            let parent_id = state.selected_run_id();
            let (expanded_prompt, _) = expand_prompt_references(&state.project_root, &prompt);
            let count = workers.len();
            let mut failed = false;
            for w in workers {
                if !state.send_or_warn(
                    writer,
                    &ClientRequest::Start {
                        bot_id: None,
                        trigger: None,
                        project_root: state.project_root.clone(),
                        prompt: expanded_prompt.clone(),
                        worker: Some(w),
                        reviewer: None,
                        no_review: false,
                        auto_merge: false,
                        parent_run_id: parent_id.clone(),
                        role_name: Some("hunter".to_owned()),
                        isolated_worktree: true,
                        model: None,
                        effort: None,
                        soul: None,
                    },
                ) {
                    failed = true;
                    break;
                }
            }
            if !failed {
                state.banner = Some(format!("Started compare ({count} isolated runs)"));
            }
        }
        InputAction::Advise {
            project_root,
            prompt,
            worker,
        } => {
            let (expanded_prompt, _) = expand_at_file_references(&project_root, &prompt);
            if state.send_or_warn(
                writer,
                &ClientRequest::Start {
                    bot_id: None,
                    trigger: None,
                    project_root,
                    prompt: expanded_prompt,
                    worker: Some(worker),
                    reviewer: None,
                    no_review: true,
                    auto_merge: false,
                    parent_run_id: None,
                    role_name: Some("adviser".to_owned()),
                    isolated_worktree: false,
                    model: None,
                    effort: None,
                    soul: None,
                },
            ) {
                state.banner = Some(format!("Asking adviser ({worker})..."));
            }
        }
        InputAction::ListMcp => {
            let servers = mcp_servers_for_listing(&state.project_root);
            if servers.is_empty() {
                state.banner =
                    Some("No MCP servers configured (.mcp.json / .dingo/mcp.json)".to_owned());
            } else {
                let names: Vec<&str> = servers.keys().map(String::as_str).collect();
                state.banner = Some(format!("MCP ({}): {}", servers.len(), names.join(", ")));
                let entries: Vec<ChatEntry> = servers
                    .iter()
                    .map(|(name, cfg)| {
                        let (transport, endpoint) = match cfg.resolved_transport() {
                            Ok(kind) => {
                                let endpoint = match kind {
                                    dingo_core::mcp::McpTransportKind::Stdio => {
                                        if cfg.args.is_empty() {
                                            cfg.command.clone()
                                        } else {
                                            format!("{} {}", cfg.command, cfg.args.join(" "))
                                        }
                                    }
                                    _ => cfg
                                        .url
                                        .clone()
                                        .filter(|url| !url.trim().is_empty())
                                        .unwrap_or_else(|| cfg.command.clone()),
                                };
                                (kind.as_str(), endpoint)
                            }
                            Err(_) => ("invalid", cfg.command.clone()),
                        };
                        let state_label = if cfg.disabled { "disabled" } else { "enabled" };
                        ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!("mcp {name}: [{transport}] {state_label} {endpoint}"),
                        }
                    })
                    .collect();
                push_system_entries(state, entries);
            }
        }
        InputAction::McpEnable { name } => {
            match dingo_core::mcp::set_project_server_enabled(&state.project_root, &name, true) {
                Ok(()) => mcp_report(
                    state,
                    StatusTag::Info,
                    format!("MCP: enabled server '{name}' in .mcp.json"),
                ),
                Err(err) => mcp_report(
                    state,
                    StatusTag::Error,
                    format!("MCP: enable '{name}' failed: {err}"),
                ),
            }
        }
        InputAction::McpDisable { name } => {
            match dingo_core::mcp::set_project_server_enabled(&state.project_root, &name, false) {
                Ok(()) => mcp_report(
                    state,
                    StatusTag::Info,
                    format!("MCP: disabled server '{name}' in .mcp.json"),
                ),
                Err(err) => mcp_report(
                    state,
                    StatusTag::Error,
                    format!("MCP: disable '{name}' failed: {err}"),
                ),
            }
        }
        InputAction::McpTest { name } => {
            let Some(data_dir) = state.data_dir.clone() else {
                mcp_report(
                    state,
                    StatusTag::Error,
                    "MCP: test unavailable: data_dir missing".to_owned(),
                );
                return false;
            };
            match dingo_core::mcp::test_project_server(&state.project_root, &name, &data_dir) {
                Ok(tools) => {
                    let count = tools.len();
                    state.banner = Some(format!(
                        "MCP: server '{name}' OK ({count} tool{})",
                        if count == 1 { "" } else { "s" }
                    ));
                    let listed = if tools.is_empty() {
                        "no tools".to_owned()
                    } else {
                        let names: Vec<String> = tools
                            .iter()
                            .map(|tool| tool.name.split_whitespace().collect::<Vec<_>>().join(" "))
                            .collect();
                        let shown: Vec<&str> = names.iter().take(20).map(String::as_str).collect();
                        if names.len() > 20 {
                            format!("{} (+{} more)", shown.join(", "), names.len() - 20)
                        } else {
                            shown.join(", ")
                        }
                    };
                    push_system_entries(
                        state,
                        vec![ChatEntry::Status {
                            tag: StatusTag::Info,
                            text: format!(
                                "MCP: server '{name}' connected — {count} tool(s): {listed}"
                            ),
                        }],
                    );
                }
                Err(err) => mcp_report(
                    state,
                    StatusTag::Error,
                    format!("MCP: test '{name}' failed: {err}"),
                ),
            }
        }
        InputAction::McpAdd {
            name,
            command,
            args,
        } => {
            let cfg = dingo_core::mcp::McpServerConfig {
                command: command.clone(),
                args: args.clone(),
                ..Default::default()
            };
            match dingo_core::mcp::write_project_server(&state.project_root, &name, &cfg) {
                Ok(()) => {
                    let detail = if args.is_empty() {
                        command
                    } else {
                        format!("{command} {}", args.join(" "))
                    };
                    mcp_report(
                        state,
                        StatusTag::Info,
                        format!("MCP: saved server '{name}' ({detail}) in .mcp.json"),
                    );
                }
                Err(err) => mcp_report(
                    state,
                    StatusTag::Error,
                    format!("MCP: add '{name}' failed: {err}"),
                ),
            }
        }
        InputAction::McpRemove { name } => {
            match dingo_core::mcp::remove_project_server(&state.project_root, &name) {
                Ok(()) => mcp_report(
                    state,
                    StatusTag::Info,
                    format!("MCP: removed server '{name}' from .mcp.json"),
                ),
                Err(err) => mcp_report(
                    state,
                    StatusTag::Error,
                    format!("MCP: remove '{name}' failed: {err}"),
                ),
            }
        }
        InputAction::Follow {
            run_id,
            prompt,
            draft,
        } => {
            let is_direct = state
                .runs
                .iter()
                .find(|r| r.id == run_id)
                .or_else(|| state.selected_run())
                .is_some_and(|r| {
                    matches!(
                        dingo_core::role_id_for_name(&r.role_name).as_str(),
                        "alpha" | "scout"
                    )
                });
            let (expanded_prompt, attached) =
                expand_prompt_references(&state.project_root, &prompt);
            // Reuse the same message_id when retrying a restored failed draft so daemon-side
            // `follow_receipts` deduplicates retries after a broken pipe or timeout.
            let message_id = match &state.pending_follow_id {
                Some((prev_run, prev_prompt, prev_id))
                    if prev_run == &run_id && prev_prompt == &prompt =>
                {
                    prev_id.clone()
                }
                _ => next_tui_message_id(),
            };
            // One connection path for sends: a broken socket flips the UI into reconnect mode
            // instead of leaving an undelivered message looking like it reached the daemon.
            let delivered = state.send_or_warn(
                writer,
                &ClientRequest::FollowOnce {
                    run_id: run_id.clone(),
                    message_id: message_id.clone(),
                    prompt: expanded_prompt,
                    no_review: is_direct,
                },
            );
            let entries = state.buffers.entry(run_id.clone()).or_default();
            if delivered {
                state.pending_follow_id = None;
                entries.push(ChatEntry::User(prompt.clone()));
                if !attached.is_empty() {
                    entries.push(ChatEntry::Status {
                        tag: StatusTag::Info,
                        text: format!("attached {}", attached.join(", ")),
                    });
                }
                state.banner = Some(format!("Sent follow-up to {}", short_id(&run_id)));
            } else {
                state.pending_follow_id = Some((run_id.clone(), prompt.clone(), message_id));
                // Keep the draft so the user can retry; a retry sends exactly one follow-up.
                match draft {
                    FollowDraft::Chat => {
                        if state.input_buf.is_empty() {
                            state.input_buf.set_text(prompt.clone());
                        }
                    }
                    FollowDraft::Subagent => {
                        if state.subagent_input.is_empty() {
                            state.subagent_input.set_text(prompt.clone());
                        }
                    }
                }
                let preview = truncate(&prompt, 100);
                entries.push(ChatEntry::Status {
                    tag: StatusTag::Error,
                    text: format!("Message not delivered · draft restored: {preview}"),
                });
            }
            state.auto_scroll = true;
        }
    }
    state.transcript_version = state.transcript_version.wrapping_add(1);
    state.enforce_buffers();
    state.dirty = true;
    false
}
