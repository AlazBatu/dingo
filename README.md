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

## Installation

Requires Rust (`cargo`) and `git` on macOS or Linux.

```bash
git clone https://github.com/AlazBatu/dingo.git
cd dingo
cargo install --path crates/dingo-cli
```

Start in any git repository:

```bash
dingo init       # create .dingo/config.toml
dingo doctor     # check installed CLIs, adapters, daemon, SQLite, and git status
dingo            # attach to the native TUI
dingo web        # open the local Web UI on http://127.0.0.1:7878/
```

## Pack and roles

Dingo runs a local daemon (`dingo serve`) that keeps sessions, events, and git worktrees in SQLite. Instead of juggling separate terminal tabs, one orchestrator session (`Alpha`) delegates work to role-specific child agents:

- **Scout** (`planner`) reads the codebase and maps changes without editing files.
- **Hunter** (`worker`) implements tasks inside its own git worktree branch.
- **Watchdog** (`reviewer`) audits diffs and test output before anything merges back to `main`.

You can route each role to a different CLI or model in `.dingo/config.toml`. Every worker branch checkpoints each turn and runs your test and lint commands before entering the merge queue.

## Adapters

Dingo speaks to 12 backends behind one adapter trait. Run `dingo doctor` to inspect installed binaries and declared capabilities on your machine.

| Adapter | Resume | Streaming | Interactive approval | Usage tracking | Effort control | Native tool loop |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `claude` | yes | yes | yes | yes | yes | yes |
| `codex` | yes | yes | yes | yes | yes | yes |
| `opencode` | yes | yes | no | yes | yes | yes |
| `agy` | yes | yes | no | yes | yes | yes |
| `claude-oauth` | yes | no | no | yes | yes | yes |
| `antigravity` | yes | no | no | yes | yes | yes |
| `anthropic`, `openai`, `openrouter`, `deepseek`, `ollama`, `refuseless` | no | no | no | yes | yes | yes |

## Sandbox, trust, and permissions

External CLIs and shell commands can run inside an OS sandbox (`sandbox-exec` on macOS, Landlock ABI v1 on Linux) with write access restricted to the active worktree and toolchain caches.

Project hooks, MCP definitions, and skills are hashed with SHA-256 before running (`dingo trust list`, `dingo trust approve`). A one-byte edit blocks execution until you re-approve it. Interactive tool approvals share one FIFO queue across the TUI and Web UI, and approved rules can be saved per project (`dingo perm list`).

## Everyday commands

```bash
dingo steer <run_id> "stop editing web.rs and fix the test first"
dingo skills cost           # measure skill prompt budget and downgraded entries
dingo quota                 # check 5h and 7d provider quotas and local token rollups
dingo memory search "merge" # search FTS5 project memory across sessions
dingo eval run suite.toml   # run offline deterministic evals
dingo pr create <run_id>    # open a GitHub PR from a verified worktree branch
```

Built-in DAG workflows (`plan-build`, `best-of-n`, `council`, `egm`, `review-panel`) run multi-stage pipelines across isolated worktrees and feed results into the same diff review and merge queue.

## Development

The test suite is offline and deterministic (963 tests across `dingo-core` and `dingo-cli`).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 crates/dingo-cli/tests/workspace.py   # Playwright Web UI check
```

## Documentation

- [DESIGN.md](DESIGN.md) and [PRODUCT.md](PRODUCT.md)
- [Web UI](docs/web-ui.md), [Automation](docs/automation.md), [Remote bridge](docs/remote-bridge.md), [Testing](docs/testing.md), [Contributing](docs/contribute.md)
- [CLI exit codes](docs/cli-exit-codes.md), [Event schema](docs/event-schema.md), [Roadmap](docs/roadmap.md)
- Architecture decisions: [0001 Core](docs/decisions/0001-core-architecture.md), [0002 OAuth](docs/decisions/0002-subscription-oauth-providers.md), [0003 Daemon and TUI](docs/decisions/0003-daemon-and-subagent-tui.md), [0004 Permissions](docs/decisions/0004-external-cli-permissions-and-oauth-policy.md), [0005 OS sandbox](docs/decisions/0005-os-sandbox.md)

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
