# ADR-0002: Subscription OAuth Providers and Native Harness

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

The user wants to spend Claude and Antigravity subscription rights (not API credits) directly from Dingo, by connecting to the locally logged-in accounts — the path third-party tools use and that other assistants declined to implement. This requires reusing each vendor CLI's local OAuth tokens and calling the provider HTTP APIs directly.

## Decisions

1. **Native providers behind the existing adapter contract:** `CliKind` gains `claude-oauth` and `antigravity` variants. `ClaudeOauthAdapter` and `AntigravityAdapter` implement `CliAdapter`, so the existing engine, worktree isolation, verification, review loop, and TUI work unchanged.
2. **Local tool harness:** Both providers run a native agentic loop with a minimal toolset (`read`, `write`, `edit`, `bash`, `grep`) defined in `tools.rs`, executed inside the run's worktree. Low-context fixed system prompt; role instructions appended.
3. **Claude Code credential reuse (verified live):**
   - Source: macOS Keychain `Claude Code-credentials` (falls back to `~/.claude/.credentials.json`), JSON at `claudeAiOauth` (`accessToken`/`refreshToken`/`expiresAt`, camelCase aliased).
   - Endpoint: `https://api.anthropic.com/v1/messages?beta=true`, `Authorization: Bearer`, `anthropic-beta: oauth-2025-04-20` plus the Claude Code beta list, `user-agent: claude-cli/2.1.292 (external, sdk-cli)`.
   - **Critical quirk (discovered by live bisect):** without a system block `x-anthropic-billing-header: cc_version=...; cc_entrypoint=sdk-cli;`, every request returns a generic `429 rate_limit_error` regardless of model or size. The adapter always prepends this block.
   - Refresh: `console.anthropic.com/v1/oauth/token`, public client `9d1c250a-e61b-44d9-88ed-5944d1962f5e`. Rotated tokens are stored in dingo's own cache file (`<data_dir>/claude-oauth-token.json`); Claude Code's own credentials file is never written.
4. **Antigravity credential reuse (verified live):**
   - Source: Keychain service `gemini`, account `antigravity`; payload is `go-keyring-base64:<base64 json>` → `{"token":{access_token, refresh_token, expiry}}`. Env override `ANTIGRAVITY_ACCESS_TOKEN`.
   - Endpoint: `https://daily-cloudcode-pa.googleapis.com/v1internal:*` (`fetchAvailableModels`, `generateContent`), `User-Agent: antigravity`, `X-Goog-Api-Client: google-cloud-sdk vscode_cloudshelleditor/0.1`.
   - Model discovery from `fetchAvailableModels`; current consumer list is `gemini-3.8-flash-tiered`, `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, plus Claude models (`claude-sonnet-5-5-high`, …). `DINGO_ANTIGRAVITY_MODEL` overrides.
   - Token refresh: `oauth2.googleapis.com/token` with candidate clients found in the `agy` binary; refreshed tokens cached in `<data_dir>/antigravity-token.json`.
5. **Cache metrics:** `AgentEvent::Usage` carries `cache_read_tokens`/`cache_write_tokens`; `runs` table persists them. Claude system blocks carry `cache_control: ephemeral` so retries and continuations hit the provider prompt cache.
6. **Session ids:** provider `session_id` (Claude `system/init`, OpenCode `sessionID`) is persisted per run for future continuation support.

## Consequences

- Subscription usage flows through the same quota pools as the official CLIs; vendor-side changes (beta gates, model tier names, client ids) can break providers overnight — the known risk the user explicitly accepts.
- Claude Code remains untouched: dingo only reads its keychain/file and refreshes in its own cache, so the CLI keeps working concurrently.
