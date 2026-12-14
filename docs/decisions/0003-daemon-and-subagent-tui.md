# ADR-0003: Daemon Server, Multi-Subagent TUI, and Session Continuation

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Single-shot `dingo run` invocations exit after completion and do not let users inspect multiple subagent chats side by side, send follow-up turns into an existing worktree, or monitor prompt cache efficiency across retries and follow-ups.

## Decisions

1. **Foreground Daemon and Unix Socket Bus (`crates/dingo-core/src/server.rs`):** `dingo serve` binds `<data_dir>/dingo.sock` and communicates via newline-delimited JSON (`ClientRequest` / `ServerMessage`). Active runs execute on OS threads with independent `SqliteStore` connections (WAL mode) and broadcast `RunProgress` events to all connected clients.
2. **Multi-Subagent Interactive TUI (`crates/dingo-cli/src/attach.rs`):** Running bare `dingo` (or `dingo attach`) auto-starts the daemon if needed and opens a two-pane `ratatui` workspace: sessions/runs on the left, filterable subagent chat (`All`/`Worker`/`Reviewer`/`Verify`) and live git diff (`d`) + merge (`m`) on the right, plus a bottom prompt bar for `/new`, `/worker`, and follow-up turns.
3. **Session Continuation (`CliAdapter::run_with_session`, `continue_run`):** `ClaudeAdapter` passes `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` and `--resume <session_id>`; `OpenCodeAdapter` passes `--pure` and `--session <session_id>`. Worker retries and follow-up turns reuse the stored worker `session_id` to preserve provider prompt caches.
4. **Cache Efficiency Visibility (`compute_cache_hit_pct`):** `tui.rs`, `attach.rs`, and `dingo status` compute and display `cache_read / (input + cache_read + cache_write)` percentages from persisted and live usage events.

## Consequences

- Disconnecting or closing the TUI leaves active daemon runs unaffected; reconnecting with `dingo` or `dingo attach` restores the snapshot and history.
- Follow-ups stay isolated inside the existing run's worktree branch until explicit approval via `m` in the TUI or `dingo merge`.
