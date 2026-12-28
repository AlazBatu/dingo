<div align="center">

<img src="desktop/icons/128x128@2x.png" alt="Dingo" width="88" height="88" />

# Dingo

**A local-first multi-agent workspace for coding, rooms, routines, and private on-device meetings.**

Run Claude Code, Codex, OpenCode, Antigravity, and direct API models in parallel git worktrees — controlled from a native Desktop app, a loopback Web UI, the terminal, or the CLI.

[![Beta Release](https://img.shields.io/github/v/release/AlazBatu/dingo?include_prereleases&style=flat-square&color=f59e0b&label=beta)](https://github.com/AlazBatu/dingo/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/AlazBatu/dingo/ci.yml?style=flat-square&logo=githubactions&logoColor=white&label=ci)](https://github.com/AlazBatu/dingo/actions/workflows/ci.yml)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%C2%B7%20Linux%20%C2%B7%20Windows-1f2937?style=flat-square)](#install)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-2563eb?style=flat-square)](LICENSE-MIT)

[Tour](#visual-tour) · [Install](#install) · [Features](#features) · [Voice & Meetings](#private-on-device-voice--meetings) · [Backends](#supported-backends) · [Architecture](#architecture)

<br />

<img src="assets/readme/dingo-tour.webp" alt="Screen recording of Dingo in six scenes: a request is typed, Alpha hands it to four agents, the map shows them working, an Excel file is opened and marked, then the routines calendar and a live meeting" width="960" />

<sub><i>One request, four agents in parallel, the file they made, the routines of the week and a live meeting. Recorded with demo data; the waiting is shortened.</i></sub>

</div>

---

## Why Dingo

Most coding agent tools are single-threaded terminals. **Dingo** is a single local Rust daemon (`dingo`) backed by SQLite that coordinates a whole pack of specialized agents on your machine:

- **Parallel worktrees with real gates.** Every coding task runs in its own git worktree with per-turn checkpoints. Your project's test and lint commands must exit `0` before a branch enters review or merge.
- **One workspace, many backends.** Auto-detects installed agent CLIs (`claude`, `codex`, `opencode`, `agy`) on first launch and mixes them with direct API / local models (`anthropic`, `openai`, `openrouter`, `deepseek`, `ollama`, `vllm`, `lm studio`, `groq`, `gemini`) behind a single event stream and role-routing table.
- **Rooms, Board & Routines.** Chat 1-on-1 with dedicated bots, pull multiple bots into shared **Rooms** with `@mention` routing, track project notes on a shared **Board**, and let **Routines** do recurring or one-time work on schedule.
- **Optional on-device Voice & Meetings.** Dictate into chats or Rooms and transcribe dual-channel meetings (Mic + System audio) completely offline across **75 languages** — zero per-minute cloud voice API fees, and nothing downloads unless you opt in.
- **Local-first and private.** State lives in `~/.local/share/dingo/state.db`. The web server binds strictly to `127.0.0.1`, enforces `Host`/`Origin` + per-session editor tokens, renders dynamic text without `innerHTML`, and supports OS sandboxing (macOS Seatbelt / Linux Landlock).

---

## Visual Tour

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>1. Active Chat &amp; Parallel Worktrees</strong><br />
      <sub>Run coding tasks across isolated worktrees with tool traces, per-turn checkpoints, and <code>@</code> / <code>/</code> composer actions.</sub><br /><br />
      <img src="assets/readme/01-chat.png" alt="Active Chat and Parallel Worktrees" />
    </td>
    <td width="50%" valign="top">
      <strong>2. Live Pack Graph</strong><br />
      <sub>Watch your lead agent branch implementation, research, and review work across parallel agents in real time.</sub><br /><br />
      <img src="assets/readme/02-pack-graph.png" alt="Live Pack Graph" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>3. Dedicated Bots</strong><br />
      <sub>Configure specialized personas (<code>Alpha</code>, <code>Hunter</code>, <code>Scout</code>, <code>Watchdog</code>, or custom bots) with scoped memory and provider routing.</sub><br /><br />
      <img src="assets/readme/03-bots.png" alt="Dedicated Bots" />
    </td>
    <td width="50%" valign="top">
      <strong>4. Multi-Agent Rooms</strong><br />
      <sub>Pull multiple bots into a shared room with <code>@bot</code> / <code>@everyone</code> routing, shared context, and voice dictation.</sub><br /><br />
      <img src="assets/readme/04-rooms.png" alt="Multi-Agent Rooms" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>5. Live Meeting Assistant (macOS and Windows)</strong><br />
      <sub>Dual-channel Mic + System capture across 75 offline languages with live level meters, speaker labels, custom words, and bookmarks.</sub><br /><br />
      <img src="assets/readme/05-meetings-live.png" alt="Live Meeting Assistant" />
    </td>
    <td width="50%" valign="top">
      <strong>6. Meeting Note &rarr; Summary Chat</strong><br />
      <sub>One-click summarize into a clean isolated bot chat — or attach any saved meeting note into any session with <code>@</code>.</sub><br /><br />
      <img src="assets/readme/06-meeting-chat.png" alt="Meeting Note Summary Chat" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>7. Routines on a Calendar</strong><br />
      <sub>Run a bot every night, on weekdays or once at a set time, and see what finished, failed or was missed this week.</sub><br /><br />
      <img src="assets/readme/07-routines.png" alt="Routines on a Calendar" />
    </td>
    <td width="50%" valign="top">
      <strong>8. Files Next to the Chat</strong><br />
      <sub>Open the Word, Excel, PDF and image files a session made, mark a place and say what should change.</sub><br /><br />
      <img src="assets/readme/08-files.png" alt="An Excel file open next to the chat" />
    </td>
  </tr>
</table>

---

## Install

### Desktop App (Beta — No Rust Required)

Download the installer for your platform from [**the latest GitHub release**](https://github.com/AlazBatu/dingo/releases/latest):

- **macOS (Apple Silicon):** Open `dingo-desktop-*-macos-arm64-unsigned.dmg` and drag **Dingo.app** to **Applications**.
  - Unsigned beta note: if macOS Gatekeeper blocks first launch, run `xattr -cr /Applications/Dingo.app` or allow it in **System Settings → Privacy & Security → Open Anyway**.
- **Windows (x64):** Run `dingo-desktop-*-windows-x64-unsigned.exe` (current-user NSIS installer, English & Turkish, auto-installs WebView2 if needed).
  - Unsigned beta note: if Windows SmartScreen prompts, click **More info → Run anyway**.
- **Linux (x64):** Install the `.deb` or make the `.AppImage` executable and run it.

> Desktop bundles ship the `dingo` CLI inside the app — you do **not** need Rust, Visual Studio Build Tools, or `dingo` on `PATH`.

### Quick Install

**macOS / Linux** (command line tool):

```bash
curl -fsSL https://raw.githubusercontent.com/AlazBatu/dingo/main/website/install.sh | sh
```

**Windows PowerShell** (desktop app and command line tool; set `$env:DINGO_CLI_ONLY = '1'` first to leave the app out):

```powershell
irm https://raw.githubusercontent.com/AlazBatu/dingo/main/website/install.ps1 | iex
```

Then start Dingo in any git repository:

```bash
dingo init       # create .dingo/config.toml
dingo web        # start the local Web UI and print its private link
dingo            # open Dingo in the terminal, F1 shows every key
dingo doctor     # inspect installed CLIs, credentials, daemon, Git, and SQLite
```

#### Web UI without a local terminal

Every web request needs the key in the private link, because other accounts on the machine can reach the port too. `dingo web` prints that link only in a terminal, never in a log.

- **Over SSH:** run `ssh -t -o ExitOnForwardFailure=yes -L 7878:127.0.0.1:7878 <host> dingo web` and open the link it prints. Use the same port number on both sides. The option stops SSH when another program on your computer already has the port, because that program would receive the key.
- **In the background** (`nohup`, a service, a script): make the key yourself and send it on stdin. The commands below print the link once the log says `listening on`. If no link appears, Dingo did not start. Run them only in a terminal, because a service would write the link to its log.

```bash
key=$(uuidgen)
DINGO_EDITOR_STDIN=1 nohup dingo web <<< "$key" > dingo-web.log 2>&1 &
pid=$!
while sleep 1 && kill -0 $pid; do
  grep -q "listening on" dingo-web.log && echo "http://127.0.0.1:7878/#bot-editor=$key" && break
done
```

Make a new key for every start. While Dingo is stopped, another account can take the port and collect the key from a tab that is still open. **Reload** in the Web UI keeps the port and the key, so your tabs stay open. Reloading into an older release that cannot keep the port ends the server, so start it again by hand. On Windows, stop and start `dingo web` to load a new build.

### Build from Source

Requires **Rust 1.92+**, **Git**, and at least one coding CLI or provider API key (plus Visual Studio C++ Build Tools on Windows).

**macOS / Linux** (command line tool):

```bash
git clone https://github.com/AlazBatu/dingo.git
cd dingo

./scripts/install-local.sh                       # builds & installs CLI atomically
cd desktop && npx --yes @tauri-apps/cli@2 build  # or: cargo tauri build
```

<details>
<summary><strong>Windows (PowerShell)</strong></summary>

```powershell
git clone https://github.com/AlazBatu/dingo.git
cd dingo

.\scripts\install-local.ps1                      # builds & installs CLI into %USERPROFILE%\.cargo\bin
cd desktop; npx --yes @tauri-apps/cli@2 build    # avoids compiling tauri-cli from source
```

</details>

---

## Features

| Area | What you get |
| --- | --- |
| **Parallel Runs & Isolation** | Git worktree per task, per-turn rewind checkpoints, branch diff inspector, exit-`0` verification gate, manual merge queue, and `dingo pr create`. |
| **Pack & Bot Profiles** | Dedicated bot personas (`Alpha`, `Hunter`, `Scout`, `Forge`, or custom profiles) with versioned instructions, scoped memory (global, project, bot, bot-project), and per-role fallback routing. |
| **Rooms** | Multi-bot group chat with `@bot` / `@everyone` routing and natural voice addressing. |
| **Board & Routines** | Shared project scratchpad, and routines on a week calendar that repeat or run once (`dingo schedule run-due`). |
| **Questions & Assumptions** | An agent can ask you to choose and shows what each choice changes. What it decided without asking you is under "Assumptions", so you can correct it: the Watchdog adds what Hunter did not mention, and Dingo asks Alpha when it forgets. Answer in the app or in the terminal. |
| **Notifications** | Dingo tells you when a session finishes or needs an answer while you look at another app (macOS and Linux). |
| **Review** | Approve or reject each change. Rejected changes hold the merge back, and one button puts them in the message box for the agent. |
| **Files** | Preview of Word, Excel, CSV, PDF, Markdown, notebooks and images next to the chat, with notes on a cell or a paragraph that go back to the agent. |
| **Browser testing (macOS)** | Agents open the page they build in Chrome, Chromium or Edge with an empty profile, click through it and take pictures. Off until you turn it on in Settings. It reaches only the project's own page and the local ports you allow. You can run an HTML file in it yourself, from the file preview; that page has no internet. |
| **Themes** | Light and dark, built-in palettes, and the color themes of your VS Code. |
| **Composer Power Tools** | `@` autocomplete for project files and saved meeting notes, `/model`, `/caffeinate` (macOS keep-awake), `/rewind`, `/fork`, `/compact`, `/goal`, and `⌘K` instant search. |
| **Multiple Frontends** | Native **Tauri Desktop app**, embedded **Web UI**, native **`ratatui` TUI** with sessions, approvals, questions and diffs, and scriptable **CLI** (`--json`) all backed by the same local daemon. |

### What an undo changes

Undo, `/rewind`, and `dingo rewind` can put your files back as they were before a turn. Only files that changed while the undone turns ran are touched.

- **Refused, with no file changed:** one of those files was changed again since (the message names it), or another session was writing in the same directory during the turn.
- **Your own checkout:** edits you make there while a turn runs, its `on_finish` hooks included, count as the turn's. Dingo never moves your branch, so a turn during which it got new commits cannot be undone.
- **Left alone:** files that git ignores, submodules, and nested repositories. What a subagent changed is undone in its own session.
- **Exact:** files come back byte for byte, whatever line-ending rules, Git LFS, or other git filters do.
- **Large files:** Dingo keeps no copy of a file over 50 MB that git does not hold already. If a turn changes one, the run says so, and its undo is refused by name until you put that file back yourself.
- **Interrupted:** if Dingo is closed during an undo, the next undo, turn, or start of the Dingo daemon takes it back or finishes it.
- **Recoverable:** the replaced files are kept in the newest 50 commits under `refs/dingo/trash/undo-*`.

In the chat, **Edit** and **Undo** offer to put the files back when there are some. To undo only the conversation, leave that off or pass `--keep-files`. The messages can come back with **Undo** in the notice that follows, as long as no files were put back.

### What a new worktree gets

Git gives a worktree the files of the last commit. Two settings add to that before the agent begins:

- **Ignored files.** List them in `.worktreeinclude` in the root of the repository, in the syntax of `.gitignore`, for example `.env`. Dingo copies the listed files that Git ignores, up to 50 MB together. It copies none when they are larger, and no file that a link takes from outside the repository.
- **A setup command.** Dingo runs it in the worktree once you approve `config.toml`, and ends it after 10 minutes. To change the limit, set `setup_secs` under `[timeouts]`.

  ```toml
  [worktree]
  setup = "npm ci"
  ```

If a file was left out or the command failed, the agent and the transcript say so. Changes that you have not committed stay in your folder. Dingo tells a subagent, and the agent that started it, which ones the worktree does not have.

### What a trust approval covers

A repository can ship hooks, MCP servers, `[verify]` commands, permission rules, schedules, and maintenance checks. None of them run or loosen your settings until you approve them with `dingo trust approve <kind>`. The command prints every setting the approval covers, and any change to them needs a new approval.

Your own settings live in `~/.dingo` and need no approval. A repository's file of the same name can only make them stricter until you approve it.

| File in `.dingo/` | What needs approval in a repository | Kind |
| --- | --- | --- |
| `config.toml` | `[verify]`, `[hooks]` and `[worktree]` commands, looser `sandbox*` settings, `alpha_solo` | `config` |
| `permissions.toml` | a looser `mode`, new `allow` entries, dropped deny or ask rules | `permissions` |
| `hooks.toml` | every hook | `hook` |
| `mcp.json`, and `.mcp.json` in the root | every server, and `disabled` entries that would switch off your own; until then your own server of the same name is used | `mcp <name>` |
| `schedules.toml` | every job | `schedules` |
| `maintenance.toml` | every check | `maintenance` |

**A repository's own Claude, OpenCode, Codex and agy settings are off until you approve them.** Without a terminal these CLIs run a repository's hooks, MCP servers, and plugins without asking, so Dingo starts them without its settings in every project. One approval per CLI turns them on. In your home folder these files are your own settings and need none. Only `.claude/settings.local.json` is not used there; move what you need to `.claude/settings.json`.

| CLI | Files the approval covers | Until then | Kind |
| --- | --- | --- | --- |
| Claude Code | `.claude/` in the project, in the folders above it up to the repository root, and in subfolders; not `.claude/worktrees/` | no hooks, model, environment variables, `allow` rules, commands, or agents of the repository; its `deny` and `ask` rules still apply | `claude` |
| OpenCode | `opencode.json(c)`, `.opencode/`, `.claude/skills/`, and `.agents/skills/` in the project and in every folder above it below your home | no config (such as model, providers, and `allow` rules), MCP servers, plugins, commands, or agents of the repository; its `deny` rules still apply | `opencode` |
| Codex | `.codex/` in the project and in the folders above it up to the repository root | no config (such as model and environment variables), MCP servers, hooks, or command rules of the repository, which counts as untrusted; Codex cannot mark it as trusted in your own Codex config | `codex` |
| agy | `.agents/`, `.agent/`, `_agents/`, `_agent/`, and `.gemini/config.json` in the project and in the folders above it up to the repository root | does not start when there is such a file, because agy has no option to leave these out; an approved fallback takes over at once | `agy` |

- **What works without an approval.** `AGENTS.md`, `CLAUDE.md` with its imports, and `.claude/rules/` still reach the agent and the Watchdog. Dingo lists the project's skills in its prompt and the agent reads them as plain instructions, so a skill's hooks, tool grants, and load commands have no effect. Claude Code does not load `CLAUDE.local.md`, rules limited to some paths, or the `CLAUDE.md` files and skills of subfolders by itself then. Dingo names them to the agent, which has to read them.
- **What a repository forbids stays forbidden.** Dingo passes on the `deny` and `ask` rules of a repository's Claude Code settings and the `deny` rules in its `opencode.json(c)`. Exceptions from them are dropped, because they could lift a rule of your own. So with `"git *": "deny"` and `"git status": "allow"`, OpenCode refuses `git status` too until you approve the settings. The run's transcript names a file whose rules could not be used. Three things cannot be passed on: hooks that block a command, Codex command rules, and rules in OpenCode's agent files.
- **What an approval covers.** The exact contents of every file in the listed places, up to 5000 files and 128 MB. Beyond that Dingo refuses the approval. Markdown files that hold only text (no frontmatter keys other than a name, a description, and the like, and no shell commands) are left out, so you can edit a plain skill without a new approval. Files that macOS and Windows create by themselves, such as `.DS_Store`, do not count. Any other change in these folders, also to a script inside a skill, needs one.
- **Edits by an agent.** At each start Dingo compares the copy in the run's worktree with what you approved. If an agent changed it, the CLI starts without the settings again. In a project you approved, Claude Code can pick up such an edit in the session that is already running. So can agy in any project, also from a file that was not there when it started.

- **See what was skipped.** The run's transcript names each skipped or broken file. `dingo doctor` lists them all with the command that approves each one.
- **Upgrading.** Older versions used most of these repository files without asking. After an upgrade, run `dingo doctor` once in each project and approve what you trust. Until then hooks, `[verify]` commands, and the repository's settings for the external CLIs do not apply. That includes the model and environment variables they set, so a run may use another account or provider, and hooks that guard against a command. Also, a sandboxed build may fail to write to a path that only the repository's `sandbox_extra_writable` allows.
- **Broken settings stop the run.** If your own `config.toml`, `permissions.toml`, or `hooks.toml` cannot be read, or holds a hook matcher or bash rule that can never match, Dingo refuses to start and names the file. A scheduled job that comes due meanwhile stays on record in `dingo schedule list` and starts once the file works.
- **What `allow` means.** With `mode = "ask"` in a file you wrote or approved, the tools in its `allow` list run without a prompt. If something else raised the mode to `ask`, they keep the `auto` checks, so `git push` still asks.

- **Scripts are not covered.** Approving `./scripts/check.sh` approves that command, not the file. The file can change later, and in a worktree run the copy that runs is one the agent can edit. The same goes for files outside the listed folders that a vendor CLI's settings start or load.
- **Agents cannot approve or revoke.** `dingo trust approve` and `dingo trust revoke` are refused inside a Dingo run. Dingo looks at `DINGO_RUN_ID` and at the programs above the command, so unsetting the variable does not help. One gap remains: a process that detached itself, so that the one that started it has ended, no longer shows where it came from. To limit where an agent's shell can write, set `sandbox = "workspace_write"` in `~/.dingo/config.toml` (macOS and Linux).
- **Files that give rights ask first.** Before an agent writes to `.mcp.json`, to the settings and hooks of Claude Code and Codex, to `.git/hooks` or to `.dingo`, Dingo asks you, in the project and in your home folder. The same holds for `~/.claude.json` and your own Git settings. `.git/config` stays closed. With **Full access** nothing asks. Dingo judges a shell command by its text, so a script that writes such a file by itself is not noticed. A command that makes a link and then writes asks as well, since the link can lead to such a file. With that sandbox on, Claude Code, OpenCode, agy and Codex cannot write these files on macOS at all, except `~/.claude.json`, where Claude Code keeps its sessions. `git push -u` and `git branch -m` then report that they cannot write `.git/config`. On Linux the sandbox cannot close single files in a folder that is open.

### What agents may do

Claude, Codex, OpenCode and agy work in Dingo as they do in their own terminal: with their own tools, MCP servers and subagents, and with what they leave running after an answer. Each asks by its own rules, and its question comes to you in the chat. In **Settings → General** you choose the mode of each program:

| Program | Modes, the default first |
| --- | --- |
| Claude | Auto, Ask for approval, Accept edits, Full access |
| Codex | Work in the project, Ask for approval, Approve for me, Full access |
| OpenCode | OpenCode's own rules, Ask for approval |
| agy | Auto, Ask for approval, Full access |
| API models, such as OpenAI, Refuseless and Ollama | Auto, Ask for approval, Full access |

- **Above the modes** stands one setting for all of them: "Ask about everything" and "Read only" overrule each mode.
- **In every mode** Dingo's own database stays closed to agents on macOS, and a repository's own settings wait for your approval.
- **Alpha works itself.** It changes files in your project folder and starts Hunter for large work, which Hunter does in a separate copy made from the last commit. To let Alpha only hand out work, set `alpha_solo = false` under `[defaults]` in `~/.dingo/config.toml` or in a project's `.dingo/config.toml`.

- **API models work the same way.** Dingo leads them itself: they remember the session, show the answer while it is written, look at pictures, hear what you write while they work, and leave a server running. They search the web through Exa's public search, which gets the query and needs no key. To switch it off, add `web_search` to `disabled_tools` in `~/.dingo/permissions.toml`.
- **Every agent hears you while it works,** after the step it is at.
- **Stop ends everything** the session left running, also what an agent started with `nohup`.
- **"Read only" is a sandbox** on macOS and Linux: the agent then writes nothing but its own sessions and caches.

### Add a provider

A provider that Dingo does not know needs a few lines in `~/.dingo/providers.toml`. It then appears in the settings and in every command like the others. Dingo reads this file from your home folder only.

```toml
# A model behind an address that speaks OpenAI's Chat Completions.
# With `speaks = "messages"` it is Anthropic's Messages.
[groq]
name = "Groq"
base_url = "https://api.groq.com/openai/v1"
key_env = "GROQ_API_KEY"          # or store the key with /key groq <api-key>
models = ["qwen/qwen3-32b"]
context = 131072                  # tokens, optional

# An agent on this computer that speaks the Agent Client Protocol.
[gemini-cli]
name = "Gemini CLI"
command = ["gemini", "--acp"]
login = "gemini"
state = [".gemini"]               # what it may write in a read-only session
modes = { read = "plan", ask = "default", full = "yolo" }  # its own names
```

`dingo doctor` says what is wrong in the file. Dingo does not know which files of a repository such an agent reads, so they need no approval.

### What the sandbox lets a command write

With `sandbox = "workspace_write"` under `[defaults]`, shell commands and checks can write to the workspace, temporary files, and the download caches of common package managers. They cannot write to installed tools, toolchains, or settings. So `npx` with a package that is not installed, `cargo install`, or a new toolchain fails with "Operation not permitted" or "Permission denied".

- **Allow more.** List folders in your own config, for example `sandbox_extra_writable = ["~/.cache/huggingface"]` under `[defaults]` in `~/.dingo/config.toml`. If a listed path is a link inside another writable folder, list the link's target instead.
- **uv downloads twice.** `uvx` runs tools straight from uv's cache, so sandboxed commands use a separate one, `sandbox-cache/uv` in Dingo's data directory (`~/.local/share/dingo`). The first sandboxed install downloads packages you may already have, and the second cache takes disk space. You can delete it at any time.
- **Codex on macOS uses its own sandbox.** macOS cannot start it inside Dingo's, so Dingo gives Codex the same limits as a permission profile, with its database closed as well. Commands have no network and cannot change `.git` or Codex's settings. When one needs the network or another folder, Codex asks and you decide in Dingo. The database stays closed to a command you allow as well. MCP servers from your Codex settings run behind the same guard. This needs a Codex with permission profiles: Dingo refuses an older one and says how to update it.

### Exit codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Runtime, backend, or I/O error |
| `2` | Invalid arguments or configuration |
| `3` | Verification or review failed |
| `4` | Cancelled |
| `5` | Timed out |
| `6` | Merge conflict, uncommitted changes, or a busy run |
| `7` | Not verified: the `[verify]` commands did not run, for example because they are not approved |
| `8` | Waiting: the usage limit is reached, and the run goes on by itself when it resets |

`dingo run`, `dingo dispatch --wait`, and `dingo compare` return `7` when the work finished but nothing checked it. `dingo merge-queue` returns `7` when it left a branch unmerged for that reason.

---

## Private On-Device Voice & Meetings

Core Dingo stays lightweight — **zero voice models are bundled or downloaded until you opt in** under **Settings → Voice**.

<div align="center">
  <img src="assets/readme/voice-packs.png" alt="Dingo Modular Voice Packs" width="960" />
</div>

- **75 local speech languages (macOS and Windows desktop app):** Auto-detects your system language and downloads only the compact packs you select (~31 MB each via TinyASR, verified by SHA-256).
- **Dual-channel Meeting Assistant (macOS and Windows desktop app):** Captures your microphone and remote call audio in parallel (`AVAudioEngine` and Core Audio on macOS 14.4 or later, `ScreenCaptureKit` before that, WASAPI on Windows). When the call plays on open speakers, lines that the microphone picked up twice are dropped; macOS also cancels the echo of the built-in speakers. On Windows the call has to play on the default output device.
- **Speaker identification & Custom words:** Optional on-device speaker labeling (`Speaker 1`, `Speaker 2`, clickable rename across the note — 25 MB Apache-2.0 WeSpeaker model) plus custom vocabulary biasing for product names, acronyms, and teammates.
- **One-click Summarize:** Pick any bot and launch a clean, isolated chat session pre-loaded with the meeting transcript — or attach any meeting note in any chat via `@`.
- **Optional Read Aloud:** Local Supertonic 3 TTS for reading assistant replies aloud without cloud voice APIs. It runs in its own Python environment; Dingo downloads [uv](https://docs.astral.sh/uv/) to create it when the computer has none.

---

## Supported Backends

Nothing to configure for a first run: Dingo uses the first of `claude`, `codex`, `opencode` and `agy` that is installed and logged in. Choose another one in the message box, or for a project under `[defaults]` in `.dingo/config.toml`.

| Adapter | Type | Auth / Source |
| --- | --- | --- |
| `claude` | External CLI | Claude Code CLI |
| `codex` | External CLI | Codex CLI (`codex exec --json` / App Server) |
| `opencode` | External CLI | OpenCode CLI |
| `agy` | External CLI | Antigravity CLI. In `auto` mode it edits files but cannot run commands unless its own settings allow them; the transcript shows the first refusal of each session |
| `anthropic` | Direct API | `ANTHROPIC_API_KEY` or local OAuth (opt-in) |
| `openai`, `openrouter`, `deepseek` | Direct API | Provider API keys (environment, or stored by Dingo: macOS Keychain, Windows Credential Manager, a private file on Linux) |
| `ollama`, `vllm`, `lm studio`, `groq`, `gemini` | OpenAI-compatible | Custom profiles in **Settings → Providers** |

---

## Architecture

```mermaid
flowchart LR
  UI["Desktop App · Web UI · TUI · CLI"] -->|"loopback 127.0.0.1 / local IPC"| Daemon["dingo daemon + SQLite"]
  Daemon --> Router["Role & Fallback Router"]
  Router --> CLIs["External CLIs (Claude · Codex · OpenCode · agy)"]
  Router --> APIs["Direct & Local APIs (Anthropic · OpenAI · Ollama · ...)"]
  Daemon --> WT["Isolated Git Worktrees + Checkpoints"]
  WT --> Gate["Test & Lint Gate (exit 0)"] --> Merge["Review · Merge Queue · PR"]
  UI -. "optional on-device" .-> Voice["TinyASR · Speaker ID · Meeting Capture · Supertonic 3"]
```

- **State & Storage:** `~/.local/share/dingo/state.db` (SQLite + FTS5 search, session routing, delivery receipts, memory, routines, rooms, board). Override with `DINGO_HOME`.
- **Models & Meetings:** Voice models live outside the app bundle (`~/Library/Application Support/Dingo/Models/` on macOS) so app updates preserve your downloads. Meeting notes save as plain Markdown in `~/Documents/Dingo/Meetings` (customizable via native folder picker).

---

## Contributing & Verification

Run the full check suite before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 scripts/ci/check_web_ui.py
python3 -m playwright install webkit chromium
python3 crates/dingo-cli/tests/workspace.py

# Desktop crate
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo clippy --manifest-path desktop/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path desktop/Cargo.toml --locked
```

### Project Docs

- [Desktop app build & runtime guide](desktop/README.md)
- [CI & packaging workflows](.github/workflows/README.md)
- [Third-party notices & sidecar licenses](THIRD_PARTY_NOTICES.md)
- [Agent instructions](AGENTS.md)

---

## License

Dingo's core crates (`crates/dingo-core`, `crates/dingo-cli`) and desktop shell (`desktop/src`) are dual-licensed under [**MIT**](LICENSE-MIT) or [**Apache-2.0**](LICENSE-APACHE), at your option.

The optional standalone `dictation-tinyasr` sidecar (`desktop/tinyasr-helper/`) is isolated outside the workspace and licensed under **GPL-3.0-or-later**. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for full details.
