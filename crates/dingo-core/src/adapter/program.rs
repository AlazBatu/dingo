//! The agents that are programs of their own, whichever protocol they speak.
use super::*;
use crate::agent_commands::AgentCommand;
use crate::providers::{Acp, Program, Protocol, Provider};

/// Runs the turns of one program.
///
/// Its own tools do not go through Dingo's rules for commands and paths, except where the program
/// asks. Dingo leads the agents behind an API itself, see [`crate::native`].
#[derive(Debug, Clone)]
pub struct ProgramAgent {
    provider: &'static Provider,
    program: &'static Program,
    binary_override: Option<PathBuf>,
    model_override: Option<String>,
    effort: Option<EffortLevel>,
    home_override: Option<PathBuf>,
    wall_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl ProgramAgent {
    /// `id` has to be one of [`crate::providers::programs`].
    pub fn new(id: ProviderId) -> Self {
        let provider = id.provider();
        let Some(program) = provider.program() else {
            unreachable!("{id} is not a program");
        };
        let limits = TimeoutsConfig::default();
        Self {
            provider,
            program,
            binary_override: None,
            model_override: None,
            effort: None,
            home_override: None,
            wall_timeout: Some(Duration::from_secs(limits.agent_wall_secs)),
            idle_timeout: Some(Duration::from_secs(limits.agent_idle_secs)),
        }
    }

    pub fn with_binary(id: ProviderId, binary: impl Into<PathBuf>) -> Self {
        Self {
            binary_override: Some(binary.into()),
            ..Self::new(id)
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model_override = Some(model.into().trim().to_owned()).filter(|m| !m.is_empty());
        self
    }

    pub fn with_effort(mut self, effort: Option<EffortLevel>) -> Self {
        self.effort = effort;
        self
    }

    /// Reads OpenCode's list of models below this folder.
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home_override = Some(home);
        self
    }

    pub fn with_timeouts(mut self, wall: Option<Duration>, idle: Option<Duration>) -> Self {
        self.wall_timeout = wall;
        self.idle_timeout = idle;
        self
    }

    fn binary(&self) -> &str {
        self.binary_override
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or(self.program.binary)
    }

    fn limits(&self) -> Limits {
        Limits {
            wall: self.wall_timeout,
            idle: self.idle_timeout,
        }
    }

    pub(super) fn resolve_model_arg(
        &self,
        model: &str,
    ) -> crate::config::OpencodeVariantResolution {
        match self.home_override.as_deref() {
            Some(home) => {
                crate::config::resolve_opencode_variant_with_home(Some(home), model, self.effort)
            }
            None => crate::config::resolve_opencode_variant(model, self.effort),
        }
    }

    fn claude(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let is_private = crate::private_run::is_private();
        let mut mcp_servers = match is_private {
            true => Default::default(),
            false => runnable_mcp_servers(&request.working_dir),
        };
        let mut belongings = kept::Belongings::default();
        let tools = delegate_session_server(&request.working_dir, self.provider.id);
        let has_tools = tools.is_some();
        if let Some((registration, server)) = tools {
            mcp_servers.insert(DELEGATE_SESSION_SERVER.to_owned(), server);
            belongings.tools = registration;
        }
        let context = crate::tools::current_run_context();
        let folders = context.as_ref().filter(|_| !is_private);
        let readable = folders.map(attachment_folders).unwrap_or_default();
        // The servers can hold keys, and every program of the user can list the arguments.
        let servers = crate::mcp::to_claude_mcp_config_json(&mcp_servers);
        let servers = InstructionFile::write(&servers, "json")?;

        let held_back = held_back_for_run(ProviderId::CLAUDE, &request.working_dir);
        let mut cmd = agent_command(self.binary())?;
        let mode = live::mode(ProviderId::CLAUDE);
        let session = session_to_resume(resume_session_id);
        cmd.arg("-p")
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            .arg("--verbose")
            .arg("--include-partial-messages")
            .args(["--permission-prompt-tool", "stdio"])
            .args(["--permission-mode", claude_live::flag(mode)])
            .arg("--mcp-config")
            .arg(&servers.0)
            .arg("--settings")
            .arg(claude_run_settings(
                held_back.as_ref(),
                &request.working_dir,
                &readable,
                claude_live::always_asks(mode),
                is_private,
            ));
        belongings.files.push(servers);
        if mode == Mode::Full {
            cmd.arg("--allow-dangerously-skip-permissions");
        }
        // Claude loads the servers of the user, their plugins and their account itself. Those of the
        // repository need an approval of their own, and come with it from Dingo.
        let above = request.working_dir.ancestors();
        if is_private {
            leave_out_what_is_not_of_the_copy(&mut cmd);
        } else if held_back.is_none() && above.into_iter().any(|dir| dir.join(".mcp.json").exists())
        {
            cmd.arg("--strict-mcp-config");
        }
        let mut instructions: Vec<String> = request.role_instructions.iter().cloned().collect();
        if held_back.is_some() && !is_private {
            instructions.extend(leave_out_claude_repo_settings(
                &mut cmd,
                &request.working_dir,
            ));
        }

        if let Some(ctx) = context {
            if let Some((flag, tools)) = claude_disallowed_tools_arg(ctx.actor.delegate_only) {
                cmd.arg(flag).arg(tools);
            }
            if has_tools {
                // Dingo's own gate checks each of these calls.
                cmd.arg("--allowedTools")
                    .arg(format!("mcp__{DELEGATE_SESSION_SERVER}"));
            }
        }
        if let Some(ref model) = self.model_override {
            cmd.arg("--model").arg(model);
        }

        if let Some(level) = effort_cli_arg(self.effort) {
            cmd.arg("--effort").arg(level);
        }

        if let Some(session) = &session {
            cmd.arg("--resume").arg(session);
        }

        let instructions = instructions.join("\n\n");
        let instructions = instructions.trim();
        if cfg!(windows) || instructions.len() > MAX_ARGUMENT_BYTES {
            if !instructions.is_empty() {
                let file = InstructionFile::write(instructions, "md")?;
                cmd.arg("--append-system-prompt-file").arg(&file.0);
                belongings.files.push(file);
            }
        } else if !instructions.is_empty() {
            cmd.arg("--append-system-prompt").arg(instructions);
        }

        cmd.current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let prompt = match is_private {
            true => crate::private_run::without_pictures(&request.prompt).0,
            false => request.prompt.clone(),
        };
        let ask = live::Ask {
            pictures: live::pictures(&prompt, &readable),
            prompt,
            mode,
            model: self.model_override.clone(),
            effort: None,
            command: None,
        };
        let turn = claude_live::Turn::new(request.working_dir.clone(), mode, ask.model.clone());
        let limits = self.limits();
        converse(
            (ProviderId::CLAUDE, self.binary()),
            session.as_deref(),
            cmd,
            belongings,
            Box::new(turn),
            ask,
            limits,
            on_event,
        )
    }

    fn codex(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let command = called(ProviderId::CODEX, &request.prompt);
        let mut prompt = match &command {
            Some((AgentCommand { name, path, .. }, rest)) if path.is_some() => {
                format!("${name} {rest}")
            }
            _ => request.prompt.clone(),
        };
        let resume_session_id = resume_session_id.map(str::trim).filter(|s| !s.is_empty());
        let instructions = request
            .role_instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let ctx = crate::tools::current_run_context();
        let read_only = ctx
            .as_ref()
            .is_some_and(|c| cli_mode(c) == PermissionMode::ReadOnly);

        let delegate_only = ctx.as_ref().is_some_and(|c| c.actor.delegate_only);
        let is_live = ctx.as_ref().is_some_and(|c| c.approval_handler.is_some());
        let mode = match live::mode(ProviderId::CODEX) {
            // Without the user nothing but the sandbox can judge a command.
            Mode::Ask if !is_live => Mode::Edits,
            mode => mode,
        };
        let mut cmd = agent_command(self.binary())?;
        cmd.current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Codex refuses a folder it reaches through a link.
        let working_dir = std::fs::canonicalize(&request.working_dir)
            .unwrap_or_else(|_| request.working_dir.clone());
        #[cfg(target_os = "macos")]
        if let Some(context) = &ctx {
            cmd.current_dir(&working_dir);
            let may_write = matches!(mode, Mode::Edits | Mode::Auto);
            let build_dirs = BuildDirs::of(&context.project_root, &request.working_dir);
            let profile = crate::sandbox::codex_profile(
                &context.data_dir,
                &working_dir,
                may_write,
                &build_dirs,
            )
            .map_err(AdapterError::ExecutionFailed)?;
            let servers = crate::sandbox::codex_guarded_servers(&context.data_dir)
                .map_err(AdapterError::ExecutionFailed)?;
            // With full access Codex has no sandbox of its own, and runs in Dingo's instead.
            let own =
                (mode != Mode::Full || !is_live).then_some(profile.into_iter().chain(servers));
            for value in own.into_iter().flatten() {
                cmd.arg("-c").arg(value);
            }
        }
        let held_back = held_back_for_run(ProviderId::CODEX, &request.working_dir);
        set_codex_trust(&mut cmd, &request.working_dir, held_back.is_none());
        if let Some(text) = held_back.and_then(|_| codex_overrides(&request.working_dir)) {
            prompt = format!(
                "Follow these files instead of the AGENTS.md in the same folder:\n{text}\n\n{prompt}"
            );
        }

        if let Some(context) = ctx.as_ref().filter(|_| is_live) {
            let context = &crate::providers::modes::with_choice(context.clone(), ProviderId::CODEX);
            let scope = crate::session_tools::register(context, &request.working_dir)
                .or_else(|| crate::session_tools::register_board(context, &request.working_dir))
                .or_else(|| crate::session_tools::register_browser(context, &request.working_dir));
            if cfg!(target_os = "macos") && mode != Mode::Full {
                // Otherwise a command gets no network, even when the user allows it.
                cmd.args(["-c", "features.exec_permission_approvals=true"]);
                // Codex would warn about it in every session, and the user did not turn it on.
                cmd.args(["-c", "suppress_unstable_features_warning=true"]);
                prompt = format!("{CODEX_NETWORK}\n\n{prompt}");
            }
            cmd.arg("app-server");
            if let Some(scope) = &scope {
                cmd.arg("-c").arg(codex_session_config(
                    &std::env::current_exe()?,
                    &crate::server::socket_path(&context.data_dir),
                    &scope.0,
                    crate::browser::available(context),
                ));
                if !scope.0.starts_with("board-") && !scope.0.starts_with("browser-") {
                    prompt = format!("For delegation use the dingo_session MCP tools spawn_subagent and read_subagent instead of shell dispatch. For locked offline Cargo workspace tests needing TCP or sandbox support use project_tests. Report unavailable tools or denied permissions.\n\n{prompt}");
                }
            }
            let ask = live::Ask {
                pictures: live::pictures(&request.prompt, &attachment_folders(context)),
                prompt,
                mode,
                model: self.model_override.clone(),
                effort: self.effort.map(|effort| effort.as_str().to_owned()),
                command,
            };
            let folder = if cfg!(target_os = "macos") {
                &working_dir
            } else {
                &request.working_dir
            };
            let turn = codex_app::Turn::new(folder, resume_session_id, instructions, ask.clone());
            let belongings = kept::Belongings {
                tools: scope,
                files: Vec::new(),
            };
            let limits = self.limits();
            return converse(
                (ProviderId::CODEX, self.binary()),
                resume_session_id,
                cmd,
                belongings,
                Box::new(turn),
                ask,
                limits,
                on_event,
            );
        }

        // The read-only sandbox blocks `dingo dispatch` from the shell, so delegate-only
        // Alpha delegates through the daemon-less MCP endpoint instead.
        let _delegate_session = ctx
            .as_ref()
            .filter(|c| c.actor.delegate_only)
            .and_then(|c| delegate_endpoint(c, &std::env::current_exe().ok()?, &request.working_dir))
            .map(|(registration, server)| {
                cmd.arg("-c").arg(codex_delegate_config(&server));
                prompt = format!("For delegation use the {DELEGATE_SESSION_SERVER} MCP tools spawn_subagent and read_subagent; the shell is read-only.\n\n{prompt}");
                registration
            });
        #[cfg(target_os = "macos")]
        if let Some(context) = &ctx {
            check_codex_profile(self.binary(), &context.data_dir, &request.working_dir)?;
        }
        // Nobody can answer a question here, so Codex refuses what it would ask about. The
        // settings of the user may name a model to answer instead.
        cmd.args(["-c", "approvals_reviewer=\"user\""])
            .args(["exec", "--json"]);
        // This older setting would replace the profile from above.
        if !crate::sandbox::needs_database_guard() {
            cmd.arg("--sandbox").arg(if read_only || delegate_only {
                "read-only"
            } else {
                "workspace-write"
            });
        }
        if let Some(effort) = self.effort {
            cmd.arg("-c")
                .arg(format!("model_reasoning_effort=\"{}\"", effort.as_str()));
        }
        if let Some(ref model) = self.model_override {
            cmd.arg("--model").arg(model);
        }
        if let Some(text) = instructions {
            // Codex keeps developer instructions with the thread, also when it compacts it.
            // Text in the prompt would go out again with every turn.
            if text.len() <= MAX_ARGUMENT_BYTES {
                cmd.arg("-c").arg(format!(
                    "developer_instructions={}",
                    serde_json::json!(text)
                ));
            } else if resume_session_id.is_none() {
                prompt = format!("{text}\n\n{prompt}");
            }
        }
        if let Some(sid) = resume_session_id {
            cmd.arg("resume").arg(sid);
        }
        // `-` makes Codex read the prompt from stdin.
        cmd.arg("-");

        run_streaming_command_with_timeouts(
            self.binary(),
            cmd,
            &prompt,
            self.wall_timeout,
            self.idle_timeout,
            parse_codex_line,
            &mut |mut event| {
                if let AgentEvent::Started { model, .. } = &mut event {
                    model.clone_from(&self.model_override);
                }
                on_event(event);
            },
        )
    }

    fn acp(
        &self,
        acp: &'static Acp,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        let id = self.provider.id;
        let held_back = held_back_for_run(id, &request.working_dir);
        // agy runs the repository's hooks, MCP servers and plugins without asking, and neither an
        // option, a setting nor its trust list stops that.
        if let Some(held) = held_back
            .as_ref()
            .filter(|held| id == ProviderId::AGY && held.is_noticeable())
        {
            return Err(AdapterError::NotApproved(held.notice()));
        }
        let context = crate::tools::current_run_context();
        let mode = live::mode(id);
        let mut servers = runnable_mcp_servers(&request.working_dir);
        let mut belongings = kept::Belongings::default();
        if let Some((registration, server)) =
            delegate_session_server(&request.working_dir, self.provider.id)
        {
            servers.insert(DELEGATE_SESSION_SERVER.to_owned(), server);
            belongings.tools = registration;
        }
        let mut cmd = agent_command(self.binary())?;
        cmd.args(acp.args)
            .current_dir(&request.working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let readable = context.as_ref().map(attachment_folders).unwrap_or_default();
        let effort = effort_cli_arg(self.effort).filter(|_| self.provider.takes_effort);
        let mut ask = live::Ask {
            pictures: live::pictures(&request.prompt, &readable),
            prompt: request.prompt.clone(),
            mode,
            model: self.model_override.clone(),
            effort: effort.map(str::to_owned),
            command: called(id, &request.prompt),
        };
        if id == ProviderId::OPENCODE {
            self.set_up_opencode(&mut cmd, &mut ask, &servers, held_back.as_ref());
            // It has them from its settings.
            servers.clear();
        }
        let mut turn = acp::Turn::new(self.provider, acp, request.working_dir.clone(), ask.clone());
        turn.instructions = request.role_instructions.clone();
        let session = session_to_resume(resume_session_id);
        turn.resume.clone_from(&session);
        turn.servers = servers;
        converse(
            (id, self.binary()),
            session.as_deref(),
            cmd,
            belongings,
            Box::new(turn),
            ask,
            self.limits(),
            on_event,
        )
    }

    /// OpenCode takes the rules of Dingo and the servers as a part of its settings.
    fn set_up_opencode(
        &self,
        cmd: &mut Command,
        ask: &mut live::Ask,
        servers: &std::collections::BTreeMap<String, crate::mcp::McpServerConfig>,
        held_back: Option<&HeldBack>,
    ) {
        let mode = ask.mode;
        let mut rules = held_back.map_or_else(Vec::new, |held| {
            held.rules
                .opencode_permissions(mode == Mode::Plan, mode == Mode::Auto)
        });
        if matches!(mode, Mode::Plan | Mode::Ask) {
            // OpenCode asks about nothing by itself, and its plan agent runs any command.
            rules.splice(0..0, opencode_asks_first());
        }
        // OpenCode puts each skill it may use into every request, with its full description.
        if let Some(ctx) = crate::tools::current_run_context() {
            let off = crate::skills::switched_off_skills(Some(&ctx.data_dir), &ctx.project_root);
            rules.extend(off.into_iter().map(
                |name| serde_json::json!({"action": "skill", "resource": name, "effect": "deny"}),
            ));
        }
        cmd.env(
            "OPENCODE_CONFIG_CONTENT",
            opencode_runtime_config(
                std::env::var("OPENCODE_CONFIG_CONTENT").ok().as_deref(),
                crate::tools::current_run_context().is_some_and(|ctx| ctx.actor.delegate_only),
                servers,
                rules,
            ),
        );
        if held_back.is_some() {
            leave_out_opencode_repo_settings(cmd);
        }
        ask.model = None;
        ask.effort = None;
        if let Some(model) = &self.model_override {
            let resolution = self.resolve_model_arg(model);
            let (model, variant) = match resolution.model_arg.split_once('#') {
                Some((model, variant)) => (model, Some(variant.to_owned())),
                None => (resolution.model_arg.as_str(), None),
            };
            ask.model = Some(model.to_owned());
            ask.effort = variant;
        }
    }
}

/// The command of `cli` that this message of the user calls.
fn called(cli: ProviderId, prompt: &str) -> Option<(AgentCommand, String)> {
    let run = crate::tools::current_run_context()?;
    crate::agent_commands::called(&run.data_dir, &run.project_root, cli, prompt)
}

impl CliAdapter for ProgramAgent {
    fn kind(&self) -> ProviderId {
        self.provider.id
    }

    fn keeps_context(&self, _session_id: &str, live: bool) -> bool {
        match &self.program.speaks {
            Protocol::ClaudeCode => true,
            // `codex exec` does not tell when it shortens the conversation.
            Protocol::CodexAppServer => live,
            // Of the others nobody knows whether they tell.
            Protocol::Acp(_) => self.provider.id == ProviderId::OPENCODE,
        }
    }

    fn preflight_notices(&self) -> Vec<String> {
        let model = self.model_override.as_deref();
        let opencode = model.filter(|_| self.provider.id == ProviderId::OPENCODE);
        let warning = opencode.and_then(|model| self.resolve_model_arg(model).warning);
        warning.into_iter().collect()
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        self.run_with_session(request, None, on_event)
    }

    fn run_with_session(
        &self,
        request: &AdapterRequest,
        resume_session_id: Option<&str>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        crate::private_run::check_agent(self.provider.id, &request.working_dir)?;
        match &self.program.speaks {
            Protocol::ClaudeCode => self.claude(request, resume_session_id, on_event),
            Protocol::CodexAppServer => self.codex(request, resume_session_id, on_event),
            Protocol::Acp(acp) => self.acp(acp, request, resume_session_id, on_event),
        }
    }
}
