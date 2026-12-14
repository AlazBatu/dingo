# Dingo roadmap

## Phase 4A. Orchestrator, subagent tree, skills, and compaction (done)

- **Main orchestrator mode.** Top-level chat sessions (`role_name = "orchestrator"`) converse without creating worktrees or running per-turn reviewer loops, and delegate implementation tasks to isolated child subagents.
- **Autonomous subagent spawning.** The built-in `spawn_subagent` tool (for API and OAuth providers) and the `dingo dispatch --parent` CLI command (for subprocess CLIs such as `claude` and `opencode`) propagate `DINGO_RUN_ID` and `DINGO_DATA_DIR`.
- **Parent-child subagent tree in TUI.** SQLite (`state.db`) persists `runs.parent_run_id` and `events.role`. Both `dingo` and `dingo attach` display indented child subagents (`└─`) under their parent and let users open any subagent chat with `Enter`.
- **Agent skills (`SKILL.md`).** Dingo discovers skills in priority order across `$HOME/.agents/skills`, `<repo>/.agents/skills`, `<repo>/.claude/skills`, and `<repo>/.dingo/skills`, and provides compact catalog injection, the `load_skill` tool, `/skill`, and `dingo skills`.
- **Workspace file discovery and context compaction.** Dingo provides the built-in `glob` tool and `/compact` (`dingo compact <id>`) to summarize long sessions and reset provider session IDs.

## Phase 4B. Subagent monitoring, plan mode, cancellation, static context, and guards (done)

- **Subagent monitoring tools.** `read_subagent` inspects status, summary, tokens, and diff stats or lists children, and `wait_subagent` polls child runs until completion or timeout.
- **Static project context injection.** Dingo loads `AGENTS.md`, `CLAUDE.md`, and `.dingo/CONTEXT.md` into the static prompt prefix.
- **Read-only plan mode (`/plan`).** The `planner` role inspects code with `read`, `grep`, and `glob` without creating worktrees or allowing mutating tools (`write`, `edit`, `bash`, `spawn_subagent`).
- **Active-run cancellation (`Ctrl+X` and `/cancel`).** An abort flag cancels the daemon `Broker`, the CLI subprocess watcher (`kill -TERM`), and the tool execution loop.
- **Loop and budget guards.** `defaults.max_tool_calls` sets the per-run tool-call budget (default 80; the native tool loop allows that many model turns plus an 8-turn grace window for the final summary instead of a hard-coded 32). A doom-loop detector stops after 4 identical consecutive failing calls.
- **Direct file references (`@file`).** TUI prompts expand workspace-scoped `@path` references.

## Phase 4C. MCP client and tool permission gates (done)

- **Stdio MCP client.** `dingo-core` loads `.dingo/mcp.json` and `.mcp.json` servers and exposes external MCP tools to API and OAuth runners.
- **Tool permission policies.** Dingo supports `read-only`, `ask`, and `auto` modes and `.dingo/permissions.toml` rules with interactive approval prompts inside the `dingo` TUI.

## Phase 4D. Checkpoints, auto-compact, and multi-model orchestration (done)

- **Git checkpoints and `/rewind`.** Pre-turn snapshot refs support one-command rollback to undo agent changes.
- **LLM auto-compact.** Dingo triggers compaction at 80% context usage with a fast summary call.
- **Per-role model routing (`/model`) and merge options.** Dingo supports per-role provider and model overrides, `dingo merge --squash`, an ordered merge queue, and Best-of-N worktree comparisons.

## Phase 4E. Dynamic roles, hooks, diagnostics, and CLI commands (done)

- **Dynamic roles and discovery.** Dingo provides `create_role` and `list_roles` tools, system catalog injection from `$HOME/.dingo/roles/*.md` and `.dingo/roles/*.md`, `dingo roles`, `/roles`, and `/spawn --role <name> <task>`.
- **Lifecycle hooks, diagnostics, and web fetch.** Dingo supports `[hooks]` (`post_edit`, `on_finish`, `diagnostics`), the built-in `diagnostics` compiler and typecheck tool, and the HTTP and HTTPS `web_fetch` tool.
- **Session history and headless commands.** Dingo supports `/fork`, `/search`, `dingo logs <id>`, `dingo search`, `dingo fork`, `dingo gc`, and stdin pipe input for `dingo run`.

## Phase 4F. Callsigns, 2D map UI, and declarative DAG workflows (done)

- **Session and subagent callsigns.** Dingo assigns unique callsigns (`Atlas`, `Valkyrie`, `Zephyr`, and others), backfills SQLite rows during migration, and supports `/rename` and callsign-based CLI lookup.
- **3-column TUI (`Ctrl+G` and `Ctrl+O`).** The TUI uses a layout with Sessions, Main Chat, and a toggle between Subagent Map and Subagent Chat, with live tool and status tracking.
- **Declarative DAG workflows and EGM.** Dingo includes built-in `egm` (Elephant-Goldfish Model) and `plan-build` presets, `create_workflow`, `list_workflows`, and `run_workflow` tools for project (`.dingo/workflows/*.toml`) and global (`$HOME/.dingo/workflows/*.toml`) flows, `/workflow`, and `dingo workflows`.

## Phase 4G. Goal loop, todos, and core tools (done)

- **Autonomous `/goal` loop and stop hooks.** `goals.rs` runs a fresh-context iteration loop with verification command checks, `max_iterations` and `max_no_progress` limits, `/goal [--verify ...] [--max-iter N]`, and `dingo goal`.
- **Persistent checklists and crash recovery.** The SQLite `todos` table (`todo_read`, `todo_write`, and `/todos`) tracks root-session checklists, and `recover_stale_runs` recovers runs on daemon startup.
- **Core tools and TUI basics.** Dingo includes `bash` timeouts with process termination, `read` `offset` and `limit`, `edit` `replace_all`, `.gitignore`-aware `grep` and `glob`, bracketed paste, `Up` and `Down` prompt history, `/help`, and a `ctx: XX%` usage indicator.

## Phase 4H. Persistent memory and optional knowledge base (done)

- **Cross-session SQLite memory (`claude-mem` style).** The `memories` table supports FTS5 and `LIKE` search (`memory_search`, `memory_get`, `memory_save`, `memory_delete`), compact index injection at session start, and handoff capture on run finish, compaction, and merge (`dingo memory`, `/memory`, `/remember`, `/handoff`).
- **Optional knowledge base (`sop-docs` style).** `dingo init --with-docs` and `dingo docs init` create a single-source wiki (`SCHEMA.md`, `index.md`, `architecture.md`, `backlog.md`, `modules/`, `decisions/`, `plans/`, `.remember/now.md`) with a default `post-commit`, merge, and run-finish docs hook, pre-turn `[DOCS-GATE]` injection, `dingo docs check|resolve`, and `/docs check|resolve`.

## Phase 4I. Live model catalog and multi-provider quota tracking (done)

- **Live model discovery and autocomplete.** `fetchAvailableModels` (Antigravity, Gemini 4, Neon, and 3.x) and `opencode models` provide live `/` and `/model` autocomplete suggestions and map the `gemini` alias to `antigravity`.
- **5h, 7d, and per-model quota tracking.** Dingo tracks Claude OAuth rolling 5h and 7d windows, Antigravity per-model `remainingFraction` and reset time, OpenCode `stats --days 7`, and SQLite 5h and 7d local token rollups through `dingo quota`, `dingo models`, `/quota`, and the TUI header badge.

## Phase 5. Future and deferred work

- OS-level sandboxing (`sandbox-exec`), multi-repo workspaces, and managed background dev-server processes.
- Tree-sitter AST repo map, deferred MCP tool search, automatic 429 provider failover, and an eval and replay suite.
- Cron and daemon background jobs, GitHub pull request automation, and a remote web and Telegram control bridge.
- Hunk-level merge approval and `$EDITOR` prompt composition.
