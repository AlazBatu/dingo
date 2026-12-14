# ADR-0001: Core Architecture

- **Status:** Accepted
- **Date:** 2026-12-05

## Context

Dingo is a clean-slate, open-source orchestrator for subscription and local coding CLIs. Rather than calling raw model APIs or multiplexing brittle interactive PTY screens, Dingo runs coding CLIs in structured headless modes, isolates changes in git worktrees, and gates merges on deterministic verification.

## Decisions

1. **Language and Workspace Layout:** Implement Dingo in Rust (Edition 2021, MSRV 1.80) as a two-crate Cargo workspace: `dingo-core` (library with zero UI/network coupling) and `dingo-cli` (CLI + future native `ratatui` TUI).
2. **Interface Model:** CLI-first with a native TUI and a structured `AgentEvent` JSON protocol, keeping future Web or messaging frontends decoupled from core execution.
3. **Initial v0.1 CLI Targets:** Support `claude` (Claude Code) and `opencode` (OpenCode) first to prove the `CliAdapter` boundary across two distinct toolchains before adding additional adapters.
4. **Configuration and Runtime Storage Split:** Store shareable project settings in `.dingo/config.toml`; store local runtime data (`state.db` SQLite database and temporary worktrees) under `~/.local/share/dingo/`, overridable via `DINGO_HOME`.
5. **Merge Policy:** Default to `ManualApproval` (`dingo merge <run-id>`), with explicit opt-in `--auto-merge` per run.
6. **Licensing:** Dual-license under `MIT OR Apache-2.0` (`LICENSE-MIT` and `LICENSE-APACHE`), following Rust ecosystem conventions.

## Consequences

- Distribution ships as a single compiled binary with no Node.js or Python runtime dependency.
- Compile-time type checking and explicit `RunStatus` transitions prevent invalid lifecycle states.
- Project repositories stay clean of runtime databases and temporary worktrees.
- Phase 1 can add SQLite (`rusqlite`), async subprocess streaming (`tokio`), and real `git worktree` management inside `dingo-core` without breaking the crate boundary.
