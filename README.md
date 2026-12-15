<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/dingo-mark-dark.svg" />
  <img src="docs/assets/dingo-mark-light.svg" alt="Dingo logo" width="172" />
</picture>

# dingo

<p>
  <strong>Run multiple coding agents in parallel from one local daemon.</strong><br />
  Claude Code, Codex, OpenCode, Antigravity, and direct API models in isolated git worktrees, with a native TUI and a local Web UI.
</p>

[![Last Commit](https://img.shields.io/github/last-commit/AlazBatu/dingo/main?style=flat-square&logo=github)](https://github.com/AlazBatu/dingo/commits/main)
[![CI](https://img.shields.io/github/actions/workflow/status/AlazBatu/dingo/ci.yml?style=flat-square&logo=githubactions&logoColor=white&label=ci)](https://github.com/AlazBatu/dingo/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square)](LICENSE-MIT)

</div>

<div align="center">
  <img src="docs/assets/web-ui-light.png" alt="Dingo Web UI showing light theme, project backlog rail, session todo rail, live transcript, and multi-role agent graph" width="100%" />
  <p><em>Local Web UI (<code>dingo web</code>) in light theme with the project backlog rail, session todos, and the multi-role agent graph.</em></p>
</div>

Dingo is a local orchestrator for coding CLIs. It runs Claude Code, OpenCode, Codex, Antigravity/`agy`, and direct provider backends behind one adapter contract, each task in its own git worktree with per-turn checkpoints. A project test and lint gate must exit `0` before a branch becomes eligible for review or merge. State lives in SQLite on your machine, and you drive the work from a native `ratatui` TUI or a loopback-only Web UI. The goal is simple: hand several agents real tasks in one repository, inspect the diff, and keep the changes that passed.

## How it works

```
task (TUI, Web UI, CLI, schedule, or workflow)
  │
  ▼
.dingo/config.toml ──► role routing: worker / planner / reviewer
  │
  ▼
isolated git worktree branch          ~/.local/share/dingo/state.db
  │  prompt-cached turns,              runs, events, FTS5 search,
  │  checkpoints per turn              session routing, delivery receipts
  ▼
run test + lint commands ──► exit 0 gate ──► review ──► merge queue
  │
  ▼
dingo merge <run-id> · dingo pr create <run-id> · --auto-merge (opt-in)
```

Runtime data and worktrees go to `~/.local/share/dingo/` unless `DINGO_HOME` points elsewhere. The daemon listens on a Unix socket; `dingo web` binds only to `127.0.0.1`.

## Quick start

Requirements: Rust 1.80 or newer, Git, and at least one installed coding CLI or configured provider API key. Release tarballs are not published yet, so build from a checkout:

```bash
./scripts/install-local.sh    # builds release binary into ~/.cargo/bin/dingo
dingo init                    # create .dingo/config.toml
dingo                         # start the daemon if needed, open the TUI
dingo web                     # serve the Web UI on http://127.0.0.1:7878/
dingo doctor                  # check CLIs, OAuth tokens, daemon, SQLite, config, Git
```

`dingo doctor` reports failures across adapter binaries, OAuth credentials, daemon state, the SQLite store, project config, and whether the main checkout has uncommitted paths.

## Why Dingo

- **One adapter contract for many backends.** Structured JSON streams from external CLIs and direct provider APIs normalize into the same run lifecycle and event stream. A session can switch provider, model, and reasoning effort without changing how work is tracked.
- **Verification is a gate, not a suggestion.** Every task runs in a separate git worktree. Project test and lint commands must exit `0` before a run reaches review or merge, and merges default to manual approval (`dingo merge <run-id>`). `--auto-merge` is opt-in per run.
- **State survives crashes and disconnects.** Runtime state sits in a local SQLite database (schema v5, FTS5 search, session routing, delivery receipts). Closing the TUI leaves daemon runs alive, reattaching restores history, and startup recovers stale runs. Follow-ups keep a message ID until a receipt confirms delivery.
- **Permissions are explicit.** Choose Auto, Ask, or Read-only per session. The native tool harness honors `deny_bash`, `deny_paths`, and optional macOS Seatbelt or Linux Landlock sandboxing for shells and verification commands. External CLIs keep their own approval modes and are isolated by worktrees.
- **Built for long sessions, not one-shot prompts.** Prompt-cache hit rates are persisted and shown, turns checkpoint for rewind, and sessions can fork, compact, and run multi-step workflows, goal loops, schedules, evals, and PR creation from the same local daemon.

## Backends

External CLI adapters (`claude`, `opencode`, `codex`, `agy`) run the vendor CLI's own agent loop with its approval mode. Direct providers reuse credentials or API keys and run Dingo's native tool harness, which enforces project deny rules and the OS sandbox.

| Kind | Source |
| --- | --- |
| `claude` | Claude Code CLI |
| `opencode` | OpenCode CLI |
| `codex` | Codex CLI (`codex exec --json`, or App Server for writable sessions) |
| `agy` | Antigravity CLI (`agy -p --output-format stream-json`) |
| `claude-oauth` | Anthropic Messages API via local Claude Code OAuth credentials (opt-in) |
| `antigravity` | Google Cloud Code endpoint via local Antigravity OAuth token (opt-in) |
| `anthropic` | Anthropic Messages API with `ANTHROPIC_API_KEY` |
| `openai`, `openrouter`, `deepseek`, `refuseless` | OpenAI-compatible gateways via provider API keys |
| `ollama` | Local Ollama endpoint on `http://127.0.0.1:11434/v1` |

Defaults favor the external CLIs: `worker = OpenCode`, `reviewer = Claude`. External CLI subprocesses do not inherit Dingo's `deny_bash` or `deny_paths` rules; containment there relies on the worktree, the vendor approval mode, and the sandbox when enabled.

## CLI

`dingo --help` lists every command. The main surface:

| Area | Commands |
| --- | --- |
| Setup and runtime | `init`, `serve`, `attach`, `status`, `doctor`, `update`, `version` |
| Runs | `run`, `dispatch`, `logs`, `search`, `fork`, `compact`, `rewind`, `delete`, `steer`, `compare` |
| Review and merge | `merge`, `merge-queue`, `pr create` (requires `gh`) |
| Orchestration | `workflows`, `workflow`, `workflow-retry-step`, `goal`, `schedule list`, `schedule run-due` |
| Context and policy | `memory`, `skills`, `skills cost`, `learn`, `souls`, `roles`, `mcp`, `trust`, `perm`, `quota`, `models` |
| Evaluation and maintenance | `eval`, `replay`, `gc`, `maintenance`, `notify`, `docs`, `contribute` |

Built-in workflow templates include `egm`, `plan-build`, `council`, `best-of-n`, and `review-panel`. Override or add templates per project under `.dingo/workflows/`. Scheduled jobs are defined in `.dingo/schedules.toml` and dispatched by cron or launchd calling `dingo schedule run-due`.

The Web UI (`dingo web`) serves an embedded three-column workspace with sessions, chat, agents, branch diff, checks, memory, merge queue, permission approvals, provider keys, and workflow template editing. It binds to `127.0.0.1`, validates `Host` and `Origin` headers, and renders dynamic text without `innerHTML`.

## Verification

Run before sending a change:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 crates/dingo-cli/tests/workspace.py   # optional Playwright Web UI check
```

## Documentation

- [Architecture: Core](docs/decisions/0001-core-architecture.md)
- [Architecture: Subscription OAuth Providers](docs/decisions/0002-subscription-oauth-providers.md)
- [Architecture: Daemon and Subagent TUI](docs/decisions/0003-daemon-and-subagent-tui.md)
- [Architecture: External CLI Permissions and OAuth Policy](docs/decisions/0004-external-cli-permissions-and-oauth-policy.md)
- [Architecture: OS Sandbox](docs/decisions/0005-os-sandbox.md)
- [Web UI](docs/web-ui.md)
- [Automation: schedules and pull requests](docs/automation.md)
- [CLI exit codes and JSON contracts](docs/cli-exit-codes.md)
- [Event schema](docs/event-schema.md)
- [Remote bridge](docs/remote-bridge.md)
- [Testing](docs/testing.md)
- [Contributing](docs/contribute.md)
- [Roadmap](docs/roadmap.md) · [Backlog](docs/backlog.md)

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
