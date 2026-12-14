# ADR-0004: External CLI Permissions and Direct OAuth Provider Policy

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Two code-review findings define the security and provider posture of Dingo and are not self-evident from the code alone:

- **R-A17:** External CLI adapters (`agy`, `claude`, `opencode`) run their own internal tool loops, so Dingo's `deny_bash`/`deny_paths` rules cannot reach inside those subprocesses. `AgyAdapter` could also start in `--dangerously-skip-permissions` when no run context was present.
- **R-P15:** Direct provider backends reuse the local Claude Code / Antigravity OAuth credentials (vendor user-agent, embedded client ids). This is a deliberate capability with known risk, not an accident.

## Decisions

1. **External CLI permission boundary (R-A17):**
   - The adapters drive the vendor CLI's own agent loop, which executes tools outside the Dingo `tools.rs` sandbox. Therefore `permissions.toml` `deny_bash` and `deny_paths` rules **cannot be enforced inside external CLI subprocesses**; they only apply to Dingo's native tool harness (Claude OAuth / Antigravity).
   - `AgyAdapter` resolves permission flags from an optional `ToolRunContext` (`adapter.rs:618`). When run context is absent it defaults to `PermissionMode::Ask`, emitting `--mode accept-edits` and **never** `--dangerously-skip-permissions`. Read-only roles emit `--mode plan`; only an explicit `PermissionMode::Auto` run maps to `--dangerously-skip-permissions`.
   - The true containment boundary is OS-level sandboxing (`sandbox-exec` on macOS, landlock on Linux), planned in Phase 5. Until then, external CLI safety rests on the vendor CLI's own approval mode plus git-worktree isolation, not on Dingo policy rules.

2. **Direct OAuth / provider policy (R-P15):**
   - Reusing Claude Code and Antigravity subscription credentials is a conscious trade-off: it spends subscription quota instead of API credits and follows the same paths as third-party tools, at the cost of vendor-gated behaviour that can break without notice.
   - **Supported CLI adapters (`claude`, `opencode`, `agy`) are the primary, recommended backends.** The defaults reflect this (`worker = OpenCode`, `reviewer = Claude`); the native `claude-oauth` and `antigravity` providers are opt-in and never the default.
   - Token caches are written atomically with `0600` permissions inside the `0700` data directory (`<data_dir>/claude-oauth-token.json`, `<data_dir>/antigravity-token.json`). Refreshes are serialized behind a process-wide refresh lock (`OnceLock<Mutex>`) and re-read the OS keychain on rotation races, so Dingo never corrupts the vendor CLI's own login. A cross-process filesystem `flock` remains the next hardening step.

## Consequences

- `agy`/`claude`/`opencode` subprocesses inherit only their own permission flags; Dingo users must rely on the vendor approval mode, worktree isolation, and (eventually) the OS sandbox for containment.
- Native OAuth providers keep working through the same `CliAdapter` contract and honour the full Dingo sandbox and deny rules, because their tool loop runs in `tools.rs`.
- Vendor beta gates, model tier names, and client ids can break the native providers overnight; this is the accepted risk that makes subscription reuse possible. Token handling stays isolated from the vendor CLI's credential store.
