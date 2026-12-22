<div align="center">

# dingo

<p>
  <strong>Run multiple coding agents in parallel from one local daemon.</strong><br />
  Claude Code, Codex, OpenCode, Antigravity, and direct API models in isolated git worktrees, with a native TUI, a desktop app, and a local Web UI.
</p>

[![Last Commit](https://img.shields.io/github/last-commit/AlazBatu/dingo/main?style=flat-square&logo=github)](https://github.com/AlazBatu/dingo/commits/main)
[![CI](https://img.shields.io/github/actions/workflow/status/AlazBatu/dingo/ci.yml?style=flat-square&logo=githubactions&logoColor=white&label=ci)](https://github.com/AlazBatu/dingo/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue?style=flat-square)](LICENSE-MIT)

</div>

Alpha coordinates coding agents locally in Dingo. It runs Claude Code, OpenCode, Codex, Antigravity/`agy`, and direct provider backends behind one adapter contract, each task in its own git worktree with per-turn checkpoints. A project test and lint gate must exit `0` before a branch becomes eligible for review or merge. State lives in SQLite on your machine, and you drive the work from the Dingo Desktop app, a native `ratatui` TUI, a loopback-only Web UI, or the CLI. The goal is simple: hand several agents real tasks in one repository, inspect the diff, and keep the changes that passed.

## How it works

```
task (Desktop UI, TUI, Web UI, CLI, schedule, or workflow)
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

Runtime data and worktrees go to `~/.local/share/dingo/` unless `DINGO_HOME` points elsewhere. The daemon listens on a local IPC endpoint: a Unix socket on macOS/Linux and a local named pipe on Windows. `dingo web` binds only to `127.0.0.1` (default port `7878`).

## Quick start: Desktop app

The Desktop app is a Tauri shell that ships Dingo's CLI as a sidecar. Installed users do **not** need Rust, `dingo` on `PATH`, or `DINGO_BIN`: the app starts `dingo web` on loopback and opens it in a native window. You still need Git and at least one agent backend (an installed coding CLI or a provider API key).

### 1. Get a build

No releases are published yet. Build artifacts are **not** downloadable from GitHub Releases, and installers are unsigned by default.

- **Use a CI artifact:** open the repository's **Actions** tab, run the manual **Package (manual)** workflow (`package.yml`) from `main`, then download the `dingo-packages-all` artifact from that run. Artifacts are kept for 14 days and contain desktop bundles (`-unsigned` or `-signed` in the filename), CLI archives, `SIGNING-STATUS.txt`, and `SHA256SUMS.txt`. The workflow uploads artifacts only; it never creates a release or tag.
- **Build locally:** requires Rust 1.92+ and Tauri CLI v2. From the repository root run:

  ```sh
  cd desktop
  cargo tauri build
  ```

  Output paths and platform prerequisites are listed in [Desktop app](desktop/README.md#package).

### 2. Install and launch

- **macOS:** open the `.dmg`, drag `Dingo.app` to Applications, and launch it. Distributors should sign and notarize macOS builds; unsigned builds are blocked by Gatekeeper. Intel and Apple Silicon bundles are built per architecture; there is no universal bundle.
- **Windows:** run the NSIS `-setup.exe` installer. It uses the WebView2 bootstrapper if the runtime is missing. Distributors should code-sign Windows installers; unsigned installers can trigger SmartScreen. Windows packaging and launch have not been exercised on a real Windows machine in this workspace; CI only formats, checks, and tests the desktop crate on `windows-latest`.
- **Linux:** install the `.deb` with your package manager, or make the `.AppImage` executable and run it. Linux packaging and launch have not been exercised on a real Linux machine in this workspace; CI only formats, checks, and tests the desktop crate on `ubuntu-latest`.

### 3. First project and agent

On first launch the **Welcome to Dingo** wizard opens:

1. **Project:** enter the absolute path to a local git repository. Worktrees and merges require git.
2. **Agent:** choose a configured backend. If none is ready, open **Provider setup** and either **Sign in** with an installed CLI or use **Add API key** for a supported provider, then click **Check status** or **Refresh**. Missing CLIs must be installed first.
3. Click a scenario card or **Open workspace**, then describe the task in the composer and send it. Later sessions can be started from the welcome view or **New session**.

### 4. Recovery

- If the app shows **Dingo başlatılamadı**, read the hint and click **Yeniden Dene** (Retry). **Tanılamayı Kopyala** copies diagnostics, and **Teknik ayrıntılar** shows the server output, resolved sidecar path, `PATH`, and discovered `git`.
- If the sidecar did not start, inspect the server output, close any other Dingo processes, and relaunch the app.
- Closing the window terminates the sidecar. Daemon runs otherwise survive disconnects: closing a TUI or browser leaves daemon runs alive, and startup recovers stale runs. Run `dingo doctor` if you also have the CLI installed on `PATH`.

### Desktop limitations

- No published releases, code-signed installers (unless the package workflow is run with signing secrets), notarization, auto-update, tray icon, native menu extras, deep links, or protocol handlers.
- Checksums in the artifact verify integrity only, not authenticity. Linux packages and CLI archives are always unsigned.
- External CLI adapters keep their own approval modes; they do not inherit Dingo's `deny_bash` or `deny_paths` rules.
- The desktop window only talks to loopback `dingo web`; it never exposes the server on the network.

## Quick start: CLI

Requirements: Rust 1.80 or newer, Git, and at least one installed coding CLI or configured provider API key. Release tarballs are not published yet, so build from a checkout.

macOS / Linux:

```bash
./scripts/install-local.sh    # builds release binary into ~/.cargo/bin/dingo
dingo init                    # create .dingo/config.toml and role templates
dingo                         # start the daemon if needed, open the TUI
dingo web                     # serve the Web UI on http://127.0.0.1:7878/
dingo doctor                  # check CLIs, OAuth tokens, daemon, SQLite, config, Git
```

Windows (PowerShell):

```powershell
cargo build --release -p dingo-cli
.\target\release\dingo.exe init
.\target\release\dingo.exe
.\target\release\dingo.exe web
.\target\release\dingo.exe doctor
```

Or install the CLI with `cargo install --path crates/dingo-cli` and run `dingo` from `%USERPROFILE%\.cargo\bin`. On Windows, Dingo runs shell commands through `cmd.exe /D /C`; hooks use `cmd /C` instead of `sh -c`.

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

### Compatible providers and role routing

In Settings, open Providers and expand **OpenAI-compatible profiles**. Choose Groq, Gemini, LM Studio, Ollama, vLLM or a custom Chat Completions server that supports tools. Enter the API base URL and an exact model ID. Dingo appends `/chat/completions`. HTTP is allowed only on loopback. A profile ID stays bound to its address, so use a new ID when moving servers.

For a profile named `team`, store the key in macOS Keychain through the form or set `DINGO_TEAM_API_KEY` in the daemon environment. Dingo keeps profile credentials separate from the default OpenAI key. In Pack routing, choose OpenAI and select `@team/vendor/model` for a profile whose model ID is `vendor/model`.

Delegated tasks use the selected role's default. To approve ordered backups, add a table like this to `.dingo/config.toml` and replace the example routes with your own.

```toml
[defaults.role_fallbacks]
Hunter = ["openai:@team/vendor/model", "ollama:local-model"]
Alpha = []
```

A role list replaces the legacy `defaults.fallback_workers` list. An empty list disables fallback for that role. Dingo tries backups for eligible provider failures, including rate limits and timeouts. Cancellation stops the run. The sidebar shows local input and output tokens for the last five hours and seven days. Live provider quotas appear separately where supported.

### Bot profiles and memory

Use the local web API to create a profile via `POST /api/bots` with a body such as

```json
{"action":"save","id":"audit","profile":{"name":"Audit","role":"planner","read_only":true,"instructions":"Check for regressions."}}
```

Pass `"bot_id":"audit"` with `prompt` and `project_root` to `POST /api/runs` to start independent sessions with that identity. `GET /api/bots?id=audit` returns its revisions. Include the active revision ID as `base` when saving changes. A running turn keeps its revision. The next turn picks up new instructions.

Project notes are shared by bots in the project. Bot notes follow one identity across projects. Bot-project notes apply only to that identity in that project. Global notes are shared everywhere. When automatic capture is enabled, Dingo extracts lessons locally and labels them in Memory. The default character budget is 6,000. Dingo archives older unpinned lessons as the budget fills.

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

## Contributor verification

Run before sending a change:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 crates/dingo-cli/tests/workspace.py   # optional Playwright Web UI check
python3 scripts/ci/check_web_ui.py            # static Web UI check (no innerHTML)
```

Desktop crate checks:

```bash
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo clippy --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path desktop/Cargo.toml
```

CI runs the root checks and native CLI/daemon/web/sidecar smoke tests on Linux, macOS, and Windows, plus the desktop checks and Web UX regression. See [CI and packaging workflows](.github/workflows/README.md) for jobs, artifact names, and signing gates.

## Documentation

- [Desktop app](desktop/README.md)
- [CI and packaging workflows](.github/workflows/README.md)
- [Website](website/README.md)
- [Agent instructions](AGENTS.md)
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
