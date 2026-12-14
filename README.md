<div align="center">

<img src="docs/assets/banner.svg" alt="Dingo — Local Multi-Agent Coding Orchestrator" width="100%" />

<br />
<br />

[![CI](https://img.shields.io/github/actions/workflow/status/AlazBatu/dingo/ci.yml?style=for-the-badge&logo=githubactions&logoColor=white&label=CI&color=22C55E)](https://github.com/AlazBatu/dingo/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-Workspace-F5C451?style=for-the-badge&logo=rust&logoColor=111214)](https://www.rust-lang.org/)
[![Tests](https://img.shields.io/badge/Tests-963%20passing-4ADE80?style=for-the-badge)](#development)
[![Platform](https://img.shields.io/badge/macOS%20%7C%20Linux-Native-60A5FA?style=for-the-badge)](#quick-start)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-A1A6B3?style=for-the-badge)](LICENSE-MIT)

<p align="center">
  <strong>Orchestrate Claude Code, Codex, OpenCode, Antigravity, and API models from one local Rust daemon.</strong><br />
  Isolated git worktrees · Verification gates · OS sandboxing · Native TUI &amp; embedded Web UI · Zero cloud lock-in.
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> ·
  <a href="#why-dingo">Why Dingo</a> ·
  <a href="#supported-adapters">Adapters</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#documentation">Docs &amp; ADRs</a>
</p>

</div>

---

<div align="center">
  <img src="docs/assets/web-ui-dark.png" alt="Dingo Embedded Web UI — Multi-Agent Workspace, Live Transcript, and Diff Inspector" width="100%" />
  <br />
  <sub><em>Dingo's embedded loopback Web UI (<code>dingo web</code>) — multi-agent pack topology, live streaming transcripts, branch diffs, cost &amp; quota views, and merge queue.</em></sub>
</div>

---

## Why Dingo

Running one coding CLI in one terminal breaks down the moment you parallelize real work. Dingo sits below your coding CLIs as a crash-safe local daemon so you can direct a pack of agents across isolated branches without losing context, corrupting your working tree, or giving up control.

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>Multi-CLI Adapter Boundary</h3>
      Normalizes structured JSON streams from <code>claude</code>, <code>codex</code>, <code>opencode</code>, <code>agy</code>, and direct API/OAuth providers behind one <code>CliAdapter</code> contract — with declared capability conformance in <code>dingo doctor</code>.
    </td>
    <td width="50%" valign="top">
      <h3>Isolated Worktrees &amp; Verification Gates</h3>
      Every task runs in its own git worktree with turn checkpoints and rewind. Explicit test and lint commands must exit <code>0</code> before review or merge into your main branch.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>OS Sandbox &amp; Content-Addressed Trust</h3>
      Optional macOS <code>sandbox-exec</code> (Seatbelt) and Linux Landlock ABI v1 confinement, PATH shims to block untracked CLI spawns, SHA-256 hook/skill trust approvals, and persistent project-scoped permission rules.
    </td>
    <td width="50%" valign="top">
      <h3>Native TUI + Embedded Web UI</h3>
      Attach from your terminal with <code>dingo</code> (<code>ratatui</code> TUI with mouse support, subagent graph, and diff panes) or open <code>dingo web</code> for a 3-column loopback workspace with diff review, cost dashboard, and visual workflow builder.
    </td>
  </tr>
</table>

---

## Quick Start

### Install from source

Requires **Rust** (`cargo`) and **git**.

```bash
git clone https://github.com/AlazBatu/dingo.git
cd dingo
cargo install --path crates/dingo-cli
```

### Run in any git repository

```bash
dingo init                  # scaffold .dingo/config.toml
dingo doctor                # verify CLIs, adapters, daemon, SQLite, and git status
dingo                       # start or attach to the native TUI
dingo web                   # launch the local Web UI on http://127.0.0.1:7878/
```

### Operational CLI highlights

```bash
dingo skills cost           # inspect skill prompt token budget & downgrades
dingo steer <run_id> "..."  # enqueue a live steer-lane message for a running agent
dingo trust list            # inspect SHA-256 approved project hooks, MCPs, and skills
dingo perm list             # manage persistent project-scoped allow/deny rules
dingo quota                 # view 5h/7d provider quota windows and local token rollups
```

---

## Supported Adapters

Dingo ships with **12 declared adapters** (`dingo doctor` verifies installed CLIs and prints the live capability matrix):

| Adapter | Resume | Streaming | Interactive Approval | Usage & Cost | Effort Control | Native Tool Loop |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **`claude`** (Claude Code CLI) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| **`codex`** (OpenAI Codex CLI) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| **`opencode`** (OpenCode CLI) | ✓ | ✓ | — | ✓ | ✓ | ✓ |
| **`agy`** (Antigravity CLI) | ✓ | ✓ | — | ✓ | ✓ | ✓ |
| **`claude-oauth`** (Direct Anthropic OAuth) | ✓ | — | — | ✓ | ✓ | ✓ |
| **`antigravity`** (Direct Antigravity API) | ✓ | — | — | ✓ | ✓ | ✓ |
| **`anthropic`** / **`openai`** / **`openrouter`** / **`deepseek`** / **`ollama`** / **`refuseless`** | — | — | — | ✓ | ✓ | ✓ |

---

## Architecture

```mermaid
flowchart LR
    subgraph Clients["Local Interfaces"]
        TUI["Native TUI<br/>(ratatui)"]
        WEB["Embedded Web UI<br/>(127.0.0.1:7878)"]
        CLI["CLI Commands<br/>(dispatch · steer · doctor)"]
    end

    subgraph Daemon["dingo serve (Local Daemon)"]
        ENG["Orchestrator &amp; DAG Workflows"]
        WT["Git Worktrees &amp; Checkpoints"]
        SBX["OS Sandbox &amp; Approvals<br/>(Seatbelt / Landlock / Trust)"]
        DB["SQLite State + FTS5 Memory<br/>+ Steer/Queue Inbox"]
    end

    subgraph Adapters["12 CliAdapter Backends"]
        CL["Claude Code"]
        CX["Codex"]
        OC["OpenCode"]
        AG["Antigravity / APIs"]
    end

    TUI <-->|Unix Socket| ENG
    WEB <-->|HTTP + SSE| ENG
    CLI -->|IPC| ENG
    ENG --> WT
    ENG --> SBX
    ENG --> DB
    ENG --> CL & CX & OC & AG
```

---

## Built-In Capabilities

- **DAG Workflows & Goal Loops** — built-in `plan-build`, `best-of-n`, `council`, `egm`, and `review-panel` pipelines plus verification-gated autonomous goal loops.
- **Steer & Queue Delivery Lanes** — send urgent mid-turn course corrections (`dingo steer` / `POST /api/runs/<id>/steer`) without colliding with queued follow-ups.
- **Cross-Session SQLite Memory (FTS5)** — curated decisions, gotchas, and handoffs ranked ahead of automation noise (`recall_filter`), searchable across sessions.
- **Bounded Tool Output Spill** — oversized multi-MB tool outputs spill atomically to disk with UTF-8-safe head/tail previews so daemon sockets never stall.
- **Eval, Replay & Diff Review** — offline deterministic eval suites (`dingo eval`), session replay (`dingo replay`), hunk-level diff review, and automatic retrospectives.
- **Schedules & PR Automation** — daemon-managed cron jobs (`.dingo/schedules.toml`) and one-command GitHub PR creation (`dingo pr create`).

---

## Development

The entire test suite is **offline and deterministic**:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 crates/dingo-cli/tests/workspace.py   # optional Playwright Web UI verification
```

---

## Documentation

| Category | Links |
| :--- | :--- |
| **Design & Product** | [DESIGN.md](DESIGN.md) · [PRODUCT.md](PRODUCT.md) · [Roadmap](docs/roadmap.md) |
| **User & Operator Guides** | [Web UI](docs/web-ui.md) · [Automation & Schedules](docs/automation.md) · [Remote Bridge](docs/remote-bridge.md) · [Contributing](docs/contribute.md) |
| **Contracts & Testing** | [CLI Exit Codes & JSON](docs/cli-exit-codes.md) · [Event Schema](docs/event-schema.md) · [Testing Guide](docs/testing.md) |
| **Architecture Decisions (ADRs)** | [0001 Core](docs/decisions/0001-core-architecture.md) · [0002 OAuth](docs/decisions/0002-subscription-oauth-providers.md) · [0003 Daemon & TUI](docs/decisions/0003-daemon-and-subagent-tui.md) · [0004 Permissions](docs/decisions/0004-external-cli-permissions-and-oauth-policy.md) · [0005 OS Sandbox](docs/decisions/0005-os-sandbox.md) |

---

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)**, at your option.
