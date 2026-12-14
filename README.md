# Dingo

Dingo orchestrates multiple coding CLIs (Claude Code, OpenCode, Codex, Antigravity/`agy`, and API providers) from a local daemon with a native TUI and an embedded Web UI.

## Core design

- **Multi-CLI adapter boundary.** Dingo normalizes structured JSON streams from `claude`, `opencode`, `codex`, `agy`, and OAuth and API providers behind a single `CliAdapter` contract.
- **Isolated git worktrees and verification.** Dingo runs tasks inside separate worktrees, checkpoints turns, and requires explicit test and lint commands to exit `0` before review or merge.
- **Crash-safe local SQLite state.** Dingo keeps shared project configuration in `.dingo/config.toml` and stores runtime state (schema v5 with FTS5 search, session routing, and delivery receipts) and worktrees in `~/.local/share/dingo/` (`DINGO_HOME`).
- **Local daemon, native TUI, and embedded Web UI.** Attach with `dingo` (a `ratatui` TUI with mouse support, an approval queue, a subagent graph, and diff and commit panes) or open the loopback Web UI with `dingo web` (`/web`).
- **OS sandbox and scoped session tools.** Dingo supports optional macOS Seatbelt and Linux Landlock sandboxing for shells and external CLIs, PATH shims and exec-deny rules to prevent untracked CLI spawns, and turn-scoped MCP tools (`dingo_session`) for Codex.
- **DAG workflows, autonomous goal loops, and automation.** Dingo supports multi-step parallel workflows, verification-gated goal loops, persistent project memory, schedules, an eval and replay suite, and pull request creation.

## Installation

```bash
git clone https://github.com/AlazBatu/dingo.git
cd dingo
cargo install --path crates/dingo-cli
```

## Usage

```bash
dingo init                  # create .dingo/config.toml
dingo                       # start or attach to the interactive TUI
dingo web                   # start the local Web UI on http://127.0.0.1:7878/
dingo doctor                # verify CLIs, OAuth tokens, daemon, SQLite, and git status
```

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 crates/dingo-cli/tests/workspace.py   # optional Playwright Web UI check
```

## Architecture decisions and docs

- [0001: Core Architecture](docs/decisions/0001-core-architecture.md)
- [0002: Subscription OAuth Providers](docs/decisions/0002-subscription-oauth-providers.md)
- [0003: Daemon and Subagent TUI](docs/decisions/0003-daemon-and-subagent-tui.md)
- [0004: External CLI Permissions and OAuth Policy](docs/decisions/0004-external-cli-permissions-and-oauth-policy.md)
- [0005: OS Sandbox](docs/decisions/0005-os-sandbox.md)
- [Web UI](docs/web-ui.md) · [CLI Exit Codes](docs/cli-exit-codes.md) · [Event Schema](docs/event-schema.md)

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
