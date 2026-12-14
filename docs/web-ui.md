# Web UI

`dingo web` (and `/web` inside the TUI) serves a local 3-column Dingo Web UI
over `127.0.0.1`. It is not read-only. The same page starts sessions, sends
messages, approves permission requests, and merges branches. Read endpoints
query SQLite (`state.db`) directly. Mutating endpoints connect to the Dingo
daemon over `dingo.sock` and start the daemon when needed.

## Usage

```sh
dingo web            # listens on http://127.0.0.1:7878/
dingo web --port 9000
```

The server binds only to `127.0.0.1` and never listens on a non-loopback
interface.

## Workspace

- **Sessions** groups the latest 500 runs by project. Expand a session to
  inspect its descendants, filter by status, or use `/` to search. Load up to
  2,000 runs. Refreshing the page restores the selected session in that tab
  when it is in the loaded list.
- **Chat** keeps the project, branch, session, and recipient in view. Use
  **Cmd+K** or **Ctrl+K** to jump to a previous request. Type to search user and
  agent messages. Choose **Jump to latest** to resume following the conversation.
- **Agents** opens on wide screens. Choose a row for a second conversation
  alongside the first one. **Open session** moves it into the main pane.
  **Spawn** creates a tracked child. **Graph** and **Timeline** show the
  hierarchy and parallel work. **Show done** reveals completed agents there.
  External CLI tasks without a Dingo run cannot be tracked.
- **Branch changes** lists committed changes relative to the base branch.
  Open a file to fetch the patch and jump to its section in **Diff**.
  **Checks** and **Memory** remain accessible from the toolbar.
- **[** and **]** toggle the side panels. Press **?** for shortcuts.
  The sun or moon button saves the theme locally. Dark is the initial theme.

## Permissions

The mode selector applies to new turns on the current daemon. A connected
client receives the daemon's current override and outstanding approval requests.

| Mode | Behavior |
|---|---|
| Auto | Dingo applies the project's tool rules and keeps the provider's sandbox. |
| Ask | Dingo asks before launching a writable external CLI turn. Dingo tools requiring approval also prompt individually. |
| Read-only | Dingo skips worktree creation, checkpoints, verification, and finish hooks. Codex uses read-only mode. Claude, OpenCode, and agy use their planning modes. |

External CLIs run their own tool loops. Provider and OS restrictions can
still block an action. Use a daemon-backed session to answer approval requests.

Writable Codex sessions use [Codex App Server](https://developers.openai.com/codex/app-server/)
over standard input and output. The workspace sandbox stays active. When Codex
requests an exception for a command, such as Docker or a localhost connection,
Dingo checks the project's shell rules and shows the request in the web UI and TUI.
Review the command, directory and any network destination. **Approve** applies
to that request only. **Deny** sends the refusal back to Codex. Neither choice
saves a command prefix or changes the session policy. This applies in Auto and
Ask modes, including resumed sessions. Ask still prompts before the turn starts.

Read-only sessions and runs without a daemon approval handler use
`codex exec` without interactive escalation. After updating Dingo, restart
the daemon and start a new turn to use the new approval flow.

For writable Codex turns the daemon registers three MCP tools under
`dingo_session`. The registration expires when that turn ends.

- `spawn_subagent` starts a tracked child and returns its ID.
- `read_subagent` lists the current session's children.
- `project_tests` runs `cargo test --locked --offline --workspace` in the
  current workspace under Dingo's shell policy. This runs project code,
  including build scripts. When Dingo's OS sandbox is off, `project_tests`
  escalates `Auto` mode to `Ask` and requires explicit approval.

The test tool accepts no command arguments. It does not change network
permissions. Codex shell commands retain their own sandbox restrictions.

## Session model and effort

Select an orchestrator session and enter `/model codex gpt-6.3-astra`.
Use `/effort high` to set reasoning effort or `/effort default` to clear it.
Session details show the last reported model and the next turn's routing.
The active turn finishes with its original settings.

The daemon saves these choices in SQLite. Restarting it keeps the selected
provider, model, and effort. A provider change takes effect on the next message
and summarizes the old conversation once. Older sessions retain their last
provider. If the model was never recorded, the next turn shows `auto`.

For a session-specific update, send `run_id` to `POST /api/settings` and
use the session's own role. Requests without a session or targeting another
role configure daemon defaults. `GET /api/runs` returns the saved choice
in `routing`. The `worker` field identifies the provider of the current
or most recent turn.

Permission mode and reasoning effort are in one **Settings** popover in the
toolbar outside the view tabs.

## Messages and merge scope

The recipient button shows the session and next model or provider. Open it
to change the next turn in this session. Drafts stay in memory per session.
Use the paperclip, paste, or drop a PNG or JPEG to attach an image.

Follow-ups wait in the browser's local storage until the session is idle.
Keep the page open to drain the queue. Background tabs continue polling
while a delivery is queued, subject to browser throttling. Removing a queued item skips it.
Retry reuses the same `message_id`. The daemon checks its SQLite receipt
before dispatching, so identical prompts with distinct IDs remain separate.
If the daemon stops between reservation and confirmation, delivery remains
unverified. Inspect the transcript before creating a replacement message.

Merge Queue opens a read-only preview. Only the current project's candidates
start checked. Confirm the branch count to send the selected run IDs.

## Workflow templates

Open **Run Workflow** and select a template to inspect its steps, roles, and
prerequisites. Choose **Edit template** to change a prompt or its dependencies.
Use `{task}` for the request, `{dep.plan}` for the output of a prerequisite
named `plan`, or `{prev_outputs}` for all prerequisite outputs.

Saving a built-in or global template creates a project override under
`.dingo/workflows/`. Other projects keep their original template.
Running workflows keep the definition they loaded at startup.

The web editor keeps up to 50 previous definitions per project and template
under `data_dir/workflow_versions/`. Restoring a version saves the current
definition in history first. Restoring the original built-in definition
keeps a project copy in place.
If someone else saved the template, copy your draft before reopening
the editor. Reapply your changes to the latest version.

## Browser check

With Python Playwright and Chromium installed, run
`python3 crates/dingo-cli/tests/workspace.py` from the repository root.
It intercepts browser requests and exercises drafts, queue order, session
routing, agent views, navigation, search, and narrow screens with sample data.

## Narrow viewports

- Below 980px the Agent Map becomes an overlay. Below 720px the sessions
  sidebar does too.
- On first load the overlays start collapsed, so the message box is usable at
  390px and 768px without closing a panel first.
- Only one overlay panel is open at a time. Opening one closes the other, and
  closing a panel returns focus to the button that opened it.
- The view tabs move to their own toolbar row at 720px, and toolbar button
  labels shorten before any text can overlap.

## Accessibility

- View tabs follow the tab pattern. `aria-controls` names the pane,
  `aria-selected` and the roving tab index track the active tab, and
  <kbd>Left</kbd>, <kbd>Right</kbd>, <kbd>Home</kbd>, and <kbd>End</kbd> move between tabs.
- Session rows are `treeitem` elements. <kbd>Enter</kbd> and <kbd>Space</kbd> select a row,
  the twist button opens and closes subagent groups separately, and polling keeps
  keyboard focus on the same row.
- Dialogs trap <kbd>Tab</kbd> and <kbd>Shift</kbd>+<kbd>Tab</kbd>, close on
  <kbd>Esc</kbd>, and restore focus to the control that opened them.
- Slash-command suggestions expose the highlighted row through
  `aria-activedescendant` and announce it in a polite live region.
- The welcome view states the bound project and whether the daemon is running.

## Endpoints

| Method and path                | Description                                                        |
| ------------------------------ | ------------------------------------------------------------------ |
| `GET /`                        | Embedded 3-column Dingo Web UI (plain JavaScript, no external CDN). |
| `GET /api/status`              | Daemon status, cwd, and pending permission approvals.              |
| `GET /api/config`              | Available workers, roles, workflows, permission modes, and effort. |
| `GET /api/runs`                | Newest runs from SQLite (`?limit=`, default 500, max 2000).        |
| `GET /api/runs/search`         | Run IDs matching `?q=` across fields and event text (`?limit=` max 500, `q` max 200 characters). |
| `POST /api/runs`               | Start a new session or spawn a subagent (`parent_run_id`).         |
| `GET /api/runs/<id>/events`    | Run events (`?after=<seq>`).                                       |
| `GET /api/runs/<id>/diff`      | Full branch patch. Use `?summary=1` for names and added or deleted line counts. Binary counts are null. |
| `GET /api/runs/<id>/details`   | Verifications, session todos, and git checkpoints.                 |
| `POST /api/runs/<id>/follow`   | Send a follow-up message to a session or subagent.                 |
| `POST /api/runs/<id>/cancel`   | Cancel an active run.                                              |
| `POST /api/runs/<id>/merge`    | Merge a completed or ready worktree branch (`{ squash }`).         |
| `POST /api/runs/<id>/compact`  | Compact session context.                                           |
| `POST /api/runs/<id>/rewind`   | Rewind to checkpoint (`{ steps }`).                                |
| `POST /api/runs/<id>/fork`     | Fork a session.                                                    |
| `POST /api/runs/<id>/rename`   | Rename a session (`{ name }`).                                     |
| `POST /api/runs/<id>/delete`   | Delete a session (`{ force }`).                                    |
| `GET /api/merge-queue`         | Preview merge candidates (branch, base, and verification); changes nothing. |
| `POST /api/merge-queue`        | Merge only the previewed runs (`{ run_ids: [...], squash? }`).     |
| `GET /api/workflows/<name>`    | Return the spec, source, revision, and version history for `?project_root=`. |
| `POST /api/workflows/<name>/save` | Save `{ project_root, expected_revision, spec, copy_to_project }`. Set `copy_to_project` for built-in and global templates. |
| `POST /api/workflows/<name>/revert` | Restore `{ project_root, expected_revision, version }` by version ID. Both writes return HTTP 409 on a stale revision. |
| `POST /api/workflows/run`      | Execute a multi-stage workflow.                                    |
| `POST /api/goal`               | Start an autonomous goal loop.                                     |
| `POST /api/approvals/<id>`     | Approve or deny a pending permission request (`{ approved }`).     |
| `POST /api/settings`           | Update live daemon permission mode, effort, reviewer, and role model. |
| `GET /api/memory`              | List or search project memories (`?project_root=&q=&kind=`).       |
| `POST /api/memory`             | Add a project memory entry.                                        |
| `GET /api/keys`                | Check configured provider API key sources (`env` or `keychain`).   |
| `POST /api/keys`               | Save or clear a provider API key in macOS Keychain.                |
| `GET /api/skills`              | List discovered skills, pack groups, per-project priority and disabled state, and system prompt preview (`?project_root=`). |
| `POST /api/skills`             | Save per-project pinned priority order and disabled skills (`{ project_root, pinned, disabled }`) in `data_dir/project-skills.json`. |
| `GET /api/providers`           | List providers with live availability status and discovered model catalogs (`?refresh=1` to bypass the 120s cache). |

## Security notes

- **Loopback-only.** The server binds to `127.0.0.1` with a cap of 64 concurrent requests.
- **DNS-rebinding protection.** The server rejects missing, mismatched, or duplicate `Host`
  headers outside `127.0.0.1:<port>` and `localhost:<port>`.
- **CSRF protection.** The server rejects cross-origin or duplicate `Origin` headers on `POST` requests.
- **Response headers and escaping.** Every response sets `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, and a `Content-Security-Policy` (`frame-ancestors 'none'`,
  `base-uri 'none'`). The UI renders all dynamic text with `textContent` and never uses `innerHTML`.
