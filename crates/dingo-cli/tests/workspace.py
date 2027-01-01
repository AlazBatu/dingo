"""Browser test of the web UI, in the two engines that the desktop app shows it with.

    python3 crates/dingo-cli/tests/workspace.py                   # both engines
    python3 crates/dingo-cli/tests/workspace.py webkit chat edit  # one engine, the tests with these words

WebKit stands for macOS (WKWebView) and Linux (WebKitGTK), Chromium for Windows (WebView2).
Needs `python3 -m playwright install webkit chromium`.
Every request is intercepted. No real sessions, messages or Git operations.
"""

import json
import re
import socket
import subprocess
import sys
import threading
import time
from array import array
from datetime import datetime, timedelta
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse
from playwright.sync_api import Error, sync_playwright, expect

HTML = Path(__file__).resolve().parents[1] / "src/web/index.html"
NOW = int(time.time() * 1000)
ACCESS_KEY = "12345678-1234-4321-8123-123456789abc"
PRIVATE_LINK = f"http://localhost/#bot-editor={ACCESS_KEY}"
RAW_ALPHA = re.compile(r"orchestrator|orkestrat", re.IGNORECASE)


# `minWidth` and `minHeight` of the desktop app. Nothing narrower is supported, see AGENTS.md.
SMALLEST_WINDOW = {"width": 900, "height": 600}


ENGINES = ("webkit", "chromium")
engine = None


# A test shows nothing on the screen of whoever runs it, and asks them for nothing.
# A test that needs a microphone brings its own, which this leaves alone.
NO_DEVICES = """for (const ask of ['getUserMedia', 'getDisplayMedia']) {
    const devices = navigator.mediaDevices;
    if (devices && /native code/.test(devices[ask])) devices[ask] = () =>
        Promise.reject(new DOMException('A test has no microphone and no screen', 'NotAllowedError'));
}"""


def launch(playwright):
    browser = getattr(playwright, engine).launch(headless=True)
    new_page = browser.new_page

    def quiet_page(**options):
        page = new_page(**options)
        page.add_init_script(NO_DEVICES)
        return page

    browser.new_page = quiet_page
    return browser


def press(button):
    """Presses a button with the keyboard. Safari's engine gives no focus to one that is clicked."""
    button.focus()
    button.press("Enter")


def keep_errors(page, errors, console=()):
    """Collects the script errors of a page, and what it logs on the `console` levels."""
    def keep(text):
        # WebKit's words for a request that a reload or a closed page has cut off, and for a size that
        # an observer hears of one frame later. Neither is an error of the page.
        if not any(words in text for words in ("due to access control checks", "ResizeObserver loop completed")):
            errors.append(text)

    page.on("pageerror", lambda e: keep(str(e)))
    page.on("console", lambda m: keep(m.text) if m.type in console else None)


def test_public_role_names():
    root = Path(__file__).resolve().parents[3]
    files = [
        HTML, root / "desktop/README.md",
        *root.glob("*.md"),
        *root.glob("website/*.*"), *HTML.parents[1].rglob("*.rs"),
    ]
    leaks = []
    for path in files:
        if path.suffix not in (".md", ".html", ".js", ".css", ".rs") or path.name == "tests.rs":
            continue
        for n, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if not RAW_ALPHA.search(line):
                continue
            if path.suffix == ".rs":
                line = line.replace('"orchestrator"', "")
            if RAW_ALPHA.search(line):
                leaks.append(f"{path.relative_to(root)}:{n} {line.strip()[:120]}")
    assert not leaks, "\n".join(leaks)


def check_visible_role_names(page):
    lines = page.locator("body").inner_text().splitlines()
    lines.extend(page.locator("body :is([title], [aria-label], [placeholder], input):visible").evaluate_all(
        """els => els.flatMap(el => [el.title, el.getAttribute('aria-label'), el.placeholder,
            el.matches('input[type=text]') && el.value]).filter(Boolean)"""
    ))
    leaks = [line for line in lines if RAW_ALPHA.search(line)]
    assert not leaks, leaks


def session(name, prompt, status="completed", parent=None, project="dingo"):
    return dict(
        id=name.lower(), name=name, generated_name=False, prompt=prompt, project_root="/work/" + project,
        status=status, provider="codex", role="hunter" if parent else "alpha",
        parent_run_id=parent, branch="dingo/" + name.lower(), base_branch="main",
        routing=dict(provider="codex", model="gpt-6.3-astra", effort="high"),
        created_at_ms=NOW-480000, updated_at_ms=NOW-60000,
        tokens={"in": 17328, "out": 2403}, context=dict(used=54400, window=272000), cost_usd=1.42,
    )


runs = [
    session("Atlas", "Run the workspace tests", "running", "zephyr"),
    session("Zephyr", "Make queued messages survive a reconnect.", "running"),
    session("Terra", "Review session routing", parent="zephyr"),
    session("Nova", "Check the retry behavior", "ready_for_merge", "zephyr"),
    session("Aegis", "Cross-check the parser", "completed", "zephyr"),
    session("Aegis-2", "Audit the merge path", "completed", "zephyr"),
    session("Vega", "Restore the selected project"),
    session("Orion", "Improve keyboard navigation", "failed"),
    session("Echo", "Simplify the release pipeline", project="infra"),
]
merge_candidates = [
    dict(
        run_id=f"merge-{i}",
        name=f"Candidate {i + 1}",
        project_root="/work/dingo" if i < 10 else "/work/long-project-name/with-a-deep-repository-path",
        branch_name=f"feature/very-long-branch-name-that-must-wrap-without-clipping-{i + 1:02d}-and-keeps-going",
        base_branch="main",
        status="ready_for_merge",
        summary="",
        verify_commands=["cargo test -p dingo-cli"],
        last_verification=None,
    )
    for i in range(18)
]
merge_candidates[1].update(
    verify_commands=[],
    verify_blocked="the user has not approved the [verify] commands",
    last_verification=dict(command="make check", passed=False, not_run=True, exit_code=0, stdout="", stderr=""),
)
files = [
    {"name": "crates/dingo-core/src/server.rs", "add": 42, "del": 1},
    {"name": "docs/web-ui.md", "add": 1, "del": 1},
]
patch = "".join(
    "diff --git a/{0} b/{0}\n--- a/{0}\n+++ b/{0}\n@@ -1 +1 @@\n-old\n".format(f["name"])
    + "+new\n" * f["add"] for f in files
)
history = [
    dict(type="started", cli="codex", model="gpt-6.3-astra"),
    dict(type="text_delta", text="I’ll trace how the browser and daemon handle a reconnect."),
    dict(type="tool_call", name="read", input=dict(path="src/server.rs")),
    dict(type="tool_result", name="read", output="read"),
    dict(type="text_delta", text="The daemon records the message ID before dispatch. I’ll check the retry path next."),
    dict(type="text_delta", text="What happens if the daemon restarts?", user=True),
    dict(type="text_delta", text="The receipt stays in **SQLite**. I’m testing a restart with two identical prompts and different IDs."),
    dict(type="text_delta", text="Aegis-2 finished the audit."),
    dict(type="tool_call", name="read", input=dict(path="src/merge.rs")),
    dict(type="tool_result", name="read", output="read"),
    dict(type="text_delta", text="Aegis'in notu hazır: Terra tekrar denemeli."),
    dict(type="text_delta", text="[image: /Users/me/.local/share/dingo/attachments/zephyr/abc123.png] Check this screen", user=True),
    dict(type="text_delta", text="> Quoted summary line\nUser reply below", user=True),
    dict(type="error", message="interrupted"),
    dict(type="tool_call", name="update_steps", input=dict(steps=[
        dict(title="Inspect quota API", status="done"),
        dict(title="Build Quota modal", status="in_progress"),
        dict(title="Verify in Chromium", status="pending"),
    ])),
    dict(type="text_delta", text="Inline ```` ``` ```` stays text and [web.rs](file:///work/dingo/web.rs) stays clean:\n```bash\necho ok\n```"),
]
events = [
    dict(seq=i, role="user" if e.get("user") else "alpha",
         event=e, created_at_ms=NOW-(len(history)-i)*12000)
    for i, e in enumerate(history, 1)
]
posts, errors, patches, validate_calls = [], [], [], []
preflight_calls, retry_step_calls = [], []
preflight_override = {"payload": None}
retry_workflow_state = {"on": False, "retried": False, "pending_graphs": 0}
uploads = []
deleted_meetings = []
pending_approvals = []
waiting_decisions = []
past_decisions = []
machine_load = dict(measured=True, cpu=97, ram=78, runs=[dict(run_id="zephyr", cpu=61, ram=12)])
run_files = [
    dict(path="/work/dingo/out/Stock.xlsx", shown="out/Stock.xlsx", made=True, modified_ms=NOW, size=7016, kind="sheet"),
    dict(path="/work/dingo/out/offer.docx", shown="out/offer.docx", made=True, modified_ms=NOW, size=900, kind="office"),
    dict(path="/work/dingo/notes.md", shown="notes.md", made=False, modified_ms=NOW, size=20, kind="markdown"),
]
open_files = {
    "Stock.xlsx": dict(kind="sheet", parts=["Stock"], part=0, height=2, width=2, shown_width=2, merged=[], **{"from": 0}, rows=[
        [dict(t="Item", b=True, bg="#fff2cc"), dict(t="", bg="#db2777")], [dict(t="Bolt"), dict(t="14.50", n=True, f="A1*2")]]),
    "offer.docx": dict(kind="office", html='<h1 onclick="window.hacked=1">Offer</h1><p>Three <strong>steps</strong></p>'
                       '<script>window.hacked=1</script><img src="https://evil.test/x.png" onerror="window.hacked=1"><p><a href="javascript:1">Link</a></p>'),
    "notes.md": dict(kind="markdown", text="# Notes\n\nHello", editable=True),
}
features = [dict(id="questions", title="Questions from agents", about="An agent can ask you to choose.", enabled=True, own=False, options=[
    dict(key="no_answer", title="When you do not answer", value="continue", choices=[
        dict(value="continue", label="Continue if it can be undone"), dict(value="timeout", label="Continue after a while")]),
    dict(key="wait_minutes", title="How long to wait", value="15", choices=[dict(value="15", label="15 minutes")]),
]), dict(id="load", title="CPU and RAM", about="Shows how full this computer is.", enabled=True, own=False, options=[]),
    dict(id="leaving", title="Say what leaves the chat", about="One line under a message you edit or undo.", enabled=True, own=False, options=[]),
    dict(id="compact", title="Shorten a long session", about="Sooner uses fewer tokens.", switch=False, enabled=True, own=False, options=[
        dict(key="percent", title="When the model is this full", value="model", choices=[
            dict(value="model", label="80% (800k of 1M)"), dict(value="50", label="50% (500k of 1M)")])])]
status_state = dict(daemon_stale=False, active_runs=0, update_available=False)
fail_memory = {"on": False}
fail_maintenance = {"on": False}
login_calls, verify_calls = [], []
update_calls = []
onboarding_state = dict(complete=True, mode="basic")
# What differs between a Mac and other computers.
at_work = dict(hears=False)
machine = dict(key_store="macOS Keychain", awake=True, terminal=True)
update_state = dict(
    current="v0.1.0-dev", channel="dev", latest=None, update_available=False,
    url=None, checked_at=0, error=None,
)
mcp_state = dict(
    servers=[
        dict(
            name="filesystem", transport="stdio", command="npx",
            args=["-y", "@modelcontextprotocol/server-filesystem", "/work/dingo"],
            url=None, enabled=True, disabled=False, source="project", trusted=True,
            tool_count=2,
        )
    ],
    fail_get=False,
    fail_add=False,
)
providers_state = [
    dict(id="codex", label="Codex CLI", available=True, status="Logged in · gpt-6.3-astra", live=True,
         models=["gpt-6.3-astra", "gpt-6-luna"],
         model_info={"gpt-6.3-astra": dict(name="GPT-6.3-Astra", context=272000, input=1.25, output=10,
                                           default_effort="medium", efforts=["low", "medium", "high", "max"])}, auth_kind="cli_oauth", auth_source="cli",
         cli_installed=True, env_var="", login_command="codex login"),
    dict(id="claude", label="Claude CLI", available=True, status="Logged in · CLI ready", live=False,
         models=["claude-opus-5-6", "claude-sonnet-5-6"], auth_kind="cli_oauth", auth_source="oauth",
         cli_installed=True, env_var="", login_command="claude login"),
    dict(id="opencode", label="OpenCode CLI", available=True, status="Live · 2 models", live=True,
         models=["opencode-go/gpt-6-luna", "opencode-go/gemini-4-argon"], auth_kind="oauth", auth_source="oauth",
         cli_installed=True, env_var="", login_command="opencode auth login"),
    dict(id="antigravity", label="Antigravity CLI", available=False, status="Not logged in", live=False,
         models=["gemini-4-hydrogen-high"], auth_kind="cli_oauth", auth_source="none",
         cli_installed=True, env_var="", login_command="antigravity login"),
    dict(id="anthropic", label="Anthropic API", available=False, status="API key missing", live=False,
         models=["claude-opus-5-5"], auth_kind="api_key", auth_source="none",
         cli_installed=False, env_var="ANTHROPIC_API_KEY", login_command=""),
    dict(id="ollama", label="Ollama Local", available=False, status="Not running", live=False,
         models=["llama3.3"], auth_kind="local", auth_source="local",
         cli_installed=True, env_var="", login_command="ollama serve"),
]
keys_state = {
    prov: dict(provider=prov, env_var=env, status="Not set", configured=False)
    for prov, env in [
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("openai", "OPENAI_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("deepseek", "DEEPSEEK_API_KEY"),
        ("refuseless", "REFUSELESS_API_KEY"),
    ]
}
diff_review_files = [
    {
        "path": "crates/dingo-core/src/server.rs",
        "old_path": None,
        "status": "modified",
        "additions": 1,
        "deletions": 1,
        "hunks": [
            {
                "id": "0:0",
                "header": "@@ -1 +1 @@",
                "old_start": 1,
                "old_count": 1,
                "new_start": 1,
                "new_count": 1,
                "additions": 1,
                "deletions": 1,
                "lines": [
                    {"kind": "delete", "old_line": 1, "new_line": None, "text": "old"},
                    {"kind": "add", "old_line": None, "new_line": 1, "text": "new"},
                ],
            }
        ],
    },
    {
        "path": "docs/web-ui.md",
        "old_path": None,
        "status": "modified",
        "additions": 1,
        "deletions": 1,
        "hunks": [
            {
                "id": "1:0",
                "header": "@@ -1 +1 @@",
                "old_start": 1,
                "old_count": 1,
                "new_start": 1,
                "new_count": 1,
                "additions": 1,
                "deletions": 1,
                "lines": [
                    {"kind": "delete", "old_line": 1, "new_line": None, "text": "old"},
                    {"kind": "add", "old_line": None, "new_line": 1, "text": "new"},
                ],
            }
        ],
    },
]
diff_review_state = {
    "run_id": "zephyr",
    "file_decisions": {},
    "hunk_decisions": {},
    "comments": {},
    "updated_at_ms": 0,
}


def compute_diff_review_summary():
    approved = rejected = pending = 0
    for f in diff_review_files:
        for h in f["hunks"]:
            dec = diff_review_state["hunk_decisions"].get(
                h["id"], diff_review_state["file_decisions"].get(f["path"], "pending")
            )
            if dec == "approved":
                approved += 1
            elif dec == "rejected":
                rejected += 1
            else:
                pending += 1
    total = approved + rejected + pending
    return {
        "total_files": len(diff_review_files),
        "total_hunks": total,
        "approved_hunks": approved,
        "rejected_hunks": rejected,
        "pending_hunks": pending,
        "ready_to_merge": total > 0 and rejected == 0 and pending == 0,
    }


def validate_workflow_spec(spec):
    steps = (spec or {}).get("steps") or []
    if not steps:
        return dict(valid=False, errors=["workflow must define at least one step"], waves=[], edges=[])
    ids = {}
    for s in steps:
        sid = (s.get("id") or "").strip()
        if not sid:
            return dict(valid=False, errors=["step id cannot be empty"], waves=[], edges=[])
        if sid in ids:
            return dict(valid=False, errors=[f"duplicate step id '{sid}'"], waves=[], edges=[])
        if not (s.get("prompt_template") or "").strip():
            return dict(valid=False, errors=[f"step '{sid}' prompt_template cannot be empty"], waves=[], edges=[])
        ids[sid] = s
    for s in steps:
        for dep in s.get("depends_on") or []:
            if dep not in ids:
                return dict(valid=False, errors=[f"step '{s['id']}' depends on unknown step '{dep}'"], waves=[], edges=[])
            if dep == s["id"]:
                return dict(valid=False, errors=[f"step '{s['id']}' cannot depend on itself"], waves=[], edges=[])
    indeg = {sid: len(set(s.get("depends_on") or [])) for sid, s in ids.items()}
    adj = {sid: [] for sid in ids}
    edges = []
    for sid, s in ids.items():
        for dep in s.get("depends_on") or []:
            adj[dep].append(sid)
            edges.append({"from": dep, "to": sid})
    waves = []
    frontier = [sid for sid, d in indeg.items() if d == 0]
    visited = 0
    while frontier:
        waves.append(list(frontier))
        visited += len(frontier)
        nxt = []
        for u in frontier:
            for v in adj[u]:
                indeg[v] -= 1
                if indeg[v] == 0:
                    nxt.append(v)
        frontier = nxt
    if visited != len(ids):
        return dict(valid=False, errors=["dependency cycle detected in workflow"], waves=[], edges=[])
    return dict(valid=True, errors=[], waves=waves, edges=edges)


retrospective_saved = []
template = dict(name="sample", description="Plan then build", steps=[
    dict(id="plan", role="scout", prompt_template="Plan {task}", depends_on=[],
         provider=None, no_review=True, isolated=False),
    dict(id="build", role="hunter", prompt_template="Use {dep.plan}", depends_on=["plan"],
         provider="codex", model="gpt-6.3-astra", no_review=False, isolated=True),
])
workflow = dict(source="built-in", revision="initial", spec=template, versions=[])
skills_state = dict(
    project_root="/work/dingo",
    pinned=["impeccable"],
    disabled=[],
    prompt_preview="Priority skills for this project:\n- impeccable: Design craft (path: ~/.agents/skills/impeccable/SKILL.md)\n",
    skills=[
        dict(name="impeccable", description="Design craft", path="/Users/dev/.agents/skills/impeccable/SKILL.md", scope="global", group=None, pinned=True, priority=1, disabled=False),
        dict(name="poteto-mode", description="Playbook runner", path="/Users/dev/.agents/skills/poteto-mode/SKILL.md", scope="global", group=None, pinned=False, priority=None, disabled=False),
        dict(name="tdd", description="Test-driven development", path="/Users/dev/.agents/skills/tdd/SKILL.md", scope="global", group="mattpocock-skills", pinned=False, priority=None, disabled=False),
        dict(name="grilling", description="Plan stress test", path="/Users/dev/.agents/skills/grilling/SKILL.md", scope="global", group="mattpocock-skills", pinned=False, priority=None, disabled=False),
        dict(name="project-craft", description="Project craft rules", path="/work/dingo/.dingo/skills/project-craft/SKILL.md", scope="project", group=None, pinned=False, priority=None, disabled=False),
    ],
)
def skill_candidate(cid, slug, title, description):
    draft = (
        f"---\nname: {slug}\ndescription: \"{description}\"\n---\n\n"
        f"# {title}\n\n## Source sessions\n\n- run `zephyr`\n"
    )
    return dict(
        id=cid,
        slug=slug,
        title=title,
        one_line_description=description,
        confidence=0.85,
        source_run_ids=["zephyr"],
        created_at_ms=NOW,
        status="pending",
        preview=draft,
        draft_markdown=draft,
    )


skill_candidates_state = dict(
    items=[],
    explore_batches=[
        [skill_candidate(
            "cand-1", "reconnect-queue", "Reconnect queue idempotency",
            "Keep queued messages idempotent across daemon restarts.",
        )],
        [skill_candidate(
            "cand-2", "diff-review-flow", "Diff review flow",
            "Review file and hunk decisions before merge.",
        )],
        [skill_candidate(
            "cand-3", "release-notes", "Release notes draft",
            "Draft release notes from merged changes.",
        )],
    ],
    approved=[],
    rejected=[],
)
memories_state = [
    dict(
        id=1,
        project_root="/work/dingo",
        run_id="zephyr",
        kind="decision",
        title="Reconnect safety rule",
        body="Always keep message_id stable across retries.",
        tags=["queue", "role:alpha"],
        files=["crates/dingo-cli/src/web.rs"],
        pinned=True,
        created_at_ms=NOW - 60_000,
        updated_at_ms=NOW - 30_000,
        source_run=dict(id="zephyr", name="Zephyr", role="alpha", status="completed", prompt_preview="Reconnect"),
    ),
    dict(
        id=2,
        project_root="/work/dingo",
        run_id="zephyr",
        kind="handoff",
        source="handoff",
        title="Zephyr (completed) — reconnect work",
        body="Status: completed",
        tags=[],
        files=[],
        pinned=False,
        created_at_ms=NOW - 90_000,
        updated_at_ms=NOW - 90_000,
    ),
]
maintenance_state = [
    dict(
        check=dict(
            id="cargo-test",
            name="Cargo tests",
            category="tests",
            command="cargo test --workspace",
            schedule="0 3 * * *",
            enabled=True,
            description="Run workspace test suite",
        ),
        next_run_unix=int(NOW / 1000) + 3600,
        due=True,
        last_result=None,
    )
]


bots_state = [
    dict(id=1, bot_id="alpha", version=1, author="user", status="active", created_at_ms=NOW,
         profile=dict(name="Alpha", role="alpha", avatar="none", color="#f2b43c", instructions="Coordinates the pack.", soul="", skills=[], routing={}, ask=False, read_only=False, projects=[], archived=False)),
    dict(id=2, bot_id="hunter", version=1, author="user", status="active", created_at_ms=NOW,
         profile=dict(name="Hunter", role="hunter", avatar="visor", color="#4a9eff", instructions="Ships code slices.", soul="", skills=[], routing={}, ask=False, read_only=False, projects=[], archived=False)),
    dict(id=3, bot_id="scout", version=1, author="user", status="active", created_at_ms=NOW,
         profile=dict(name="Scout", role="scout", avatar="cap", color="#a876ff", instructions="Maps specs.", soul="", skills=[], routing={}, ask=False, read_only=True, projects=[], archived=False)),
    dict(id=4, bot_id="watchdog", version=1, author="user", status="active", created_at_ms=NOW,
         profile=dict(name="Watchdog", role="watchdog", avatar="glasses", color="#2eb8a6", instructions="Reviews diffs.", soul="", skills=[], routing={}, ask=False, read_only=True, projects=[], archived=False)),
]


def respond(route):
    request = route.request
    url = request.url
    path = url.split("?")[0]
    data = {}
    if "/api/" in path:
        assert request.headers.get("x-dingo-editor") == ACCESS_KEY, path
        assert ACCESS_KEY not in url
    if path.endswith("/api/dictation"):
        return route.fulfill(json={"available": False})
    if path.endswith("/api/dictation/live"):
        return route.fulfill(json={"text": None})
    if path.endswith("/api/browser"):
        return route.fulfill(json=dict(state="ready", enabled=True, has_browser=True, version="1", size=1, failure=None))
    if path.endswith("/api/load"):
        return route.fulfill(json=machine_load)
    if path.endswith("/api/themes"):
        if "label=" in url:
            return route.fulfill(json=dict(label="Quiet", dark=True, colors={
                "editor.background": "#f5f5f5", "editor.foreground": "#bbbbbb", "button.background": "#705697"}))
        return route.fulfill(json=dict(themes=[dict(label="Quiet", dark=False)]))
    if path.endswith("/api/skills/usage"):
        return route.fulfill(json=dict(days=30, servers=["docs"], usage=dict(
            sessions=12, skills={"queue-fixer": dict(calls=3, sessions=2, last_ms=NOW)}, servers={}), costs={}))
    if path.endswith("/api/decisions") and request.method == "GET":
        return route.fulfill(json=dict(decisions=past_decisions))
    if re.search(r"/runs/[^/]+/files$", path):
        return route.fulfill(json=dict(files=run_files if "/runs/zephyr/" in path else [], more=0))
    if re.search(r"/runs/[^/]+/file$", path):
        if request.method == "POST":
            posts.append((path, request.post_data_json))
            return route.fulfill(json=dict(ok=True, version="v2"))
        name = unquote(url.split("path=")[1].split("&")[0])
        return route.fulfill(json=dict(path=name, version="v1", **open_files[name.rsplit("/", 1)[-1]]))
    if path.endswith("/changed-files"):
        return route.fulfill(json=dict(files=[]))
    if path.endswith("/api/features"):
        if request.method == "POST":
            change = request.post_data_json
            part = next(f for f in features if f["id"] == change["id"])
            part["enabled"] = change.get("enabled", part["enabled"])
            for option in part["options"]:
                option["value"] = change.get("options", {}).get(option["key"], option["value"])
        return route.fulfill(json=dict(features=features))
    if path.endswith("/api/caffeinate"):
        return route.fulfill(json={"active": False, "supported": machine["awake"], "elapsed_secs": 0, "remaining_secs": None})
    if path.endswith("/api/tts"):
        return route.fulfill(json={"available": False, "voices": ["F1", "M1"]})
    if path.endswith("/api/voice-packs"):
        return route.fulfill(
            json={
                "default_language": "en",
                "system_language": "en",
                "models_dir": "/tmp/dingo-models",
                "total_stt_packs": 38,
                "packs": [
                    {
                        "id": "tinyasr-en",
                        "name": "English · Spanish · Italian · Portuguese",
                        "category": "stt",
                        "kind": "STT · Default language",
                        "description": "English, Spanish, Italian, Portuguese.",
                        "languages": ["en", "es", "it", "pt"],
                        "license": "GPL-3.0-or-later",
                        "size": "32 MB",
                        "version": 1,
                        "schema_version": 1,
                        "installed_version": 1,
                        "default_suggested": True,
                        "status": "installed",
                        "error": None,
                    },
                    {
                        "id": "tinyasr-fr-de",
                        "name": "French · German",
                        "category": "stt",
                        "kind": "STT · Language pack",
                        "description": "French, German.",
                        "languages": ["fr", "de"],
                        "license": "GPL-3.0-or-later",
                        "size": "32 MB",
                        "version": 1,
                        "schema_version": 1,
                        "installed_version": None,
                        "default_suggested": False,
                        "status": "not_installed",
                        "error": None,
                    },
                    {
                        "id": "speaker-id",
                        "name": "Identify different speakers",
                        "category": "feature",
                        "kind": "Meetings · Optional",
                        "description": "Label each remote speaker separately in meeting notes (Speaker 1, Speaker 2…).",
                        "languages": [],
                        "license": "Apache-2.0",
                        "size": "25 MB",
                        "version": 1,
                        "schema_version": 1,
                        "installed_version": None,
                        "default_suggested": False,
                        "status": "not_installed",
                        "error": None,
                    },
                ],
            }
        )
    if path.endswith(("/api/meetings", "/api/meetings/delete")):
        if path.endswith("/delete"):
            deleted_meetings.append(request.post_data_json["name"])
        return route.fulfill(
            json={
                "available": True,
                "missing": [],
                "output_dir": "/tmp/dingo-meetings",
                "lang": "en",
                "bot_id": None,
                "installed_languages": [
                    {"code": "en", "label": "English (en)"},
                    {"code": "es", "label": "Spanish (es)"},
                ],
                "active": None,
                "last_file": None,
                "last_error": None,
                "recent_files": [] if deleted_meetings else [
                    {
                        "name": "meeting-1_sync.md",
                        "title": "Weekly Sync",
                        "path": "/tmp/dingo-meetings/meeting-1_sync.md",
                        "modified": 1700000000,
                        "size": 120,
                    }
                ],
            }
        )
    if path.endswith("/api/meetings/file"):
        return route.fulfill(
            json={
                "name": "meeting-1_sync.md",
                "title": "Weekly Sync",
                "path": "/tmp/dingo-meetings/meeting-1_sync.md",
                "content": "# Weekly Sync\n\n- **[00:04] Mic:** Ship the voice catalog.\n",
            }
        )
    if path.endswith("/ui.js"):
        return route.fulfill(path=HTML.with_name("ui.js"), content_type="text/javascript; charset=utf-8")
    if path.endswith("/"):
        return route.fulfill(path=HTML, content_type="text/html")
    if "/api/attachments/zephyr/" in path and path.endswith((".png", ".jpg", ".jpeg")):
        png = bytes.fromhex(
            "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
            "0000000b4944415478da636000020000050001e9fadcd80000000049454e44ae426082"
        )
        return route.fulfill(body=png, content_type="image/png")
    if request.method == "POST" and path.endswith("/attachments"):
        uploads.append(path)
        name = f"upload{len(uploads)}.png"
        saved_path = f"/Users/me/.local/share/dingo/attachments/zephyr/{name}"
        return route.fulfill(json=dict(path=saved_path, reference=f"[image: {saved_path}] "))
    if path.endswith("/api/board"):
        if request.method == "POST":
            assert request.post_data_json == {"body":"Hello team"}
            return route.fulfill(json=dict(id=2))
        return route.fulfill(json=dict(project="/work/dingo",bots=["alpha","hunter"],more=False,
            entries=[dict(id=1,sender="alpha",recipient="hunter",status="accepted",
                          body="<b>review</b>",answer="OK",created_ms=1234)]))
    if request.method == "GET" and path.endswith("/api/bots"):
        return route.fulfill(json=dict(bots=bots_state))
    if request.method == "POST" and path.endswith("/api/bots"):
        payload = request.post_data_json or {}
        action = payload.get("action")
        if action == "save":
            bid = payload.get("id") or "custom"
            prof = payload.get("profile") or {}
            existing = next((b for b in bots_state if b["bot_id"] == bid), None)
            if existing:
                existing["version"] += 1
                existing["id"] += 10
                existing["profile"] = prof
                return route.fulfill(json=dict(revision=existing))
            rev = dict(id=100 + len(bots_state), bot_id=bid, version=1, author="user", status="active", created_at_ms=NOW, profile=prof)
            bots_state.append(rev)
            return route.fulfill(json=dict(revision=rev))
        if action == "delete":
            bid = payload.get("id")
            bots_state[:] = [b for b in bots_state if b["bot_id"] != bid]
            return route.fulfill(json=dict(revision=dict(bot_id=bid, status="deleted")))
    if path.endswith("/steer") and not at_work["hears"]:
        # The queue is for programs that take no message while they work.
        return route.fulfill(json=dict(ok=True, working=False))
    if request.method == "POST":
        payload = request.post_data_json
        if path.endswith("/workflows/validate"):
            spec = (payload or {}).get("spec") or payload or {}
            validate_calls.append(spec)
            data = validate_workflow_spec(spec)
            return route.fulfill(json=data)
        if path.endswith("/workflows/preflight"):
            preflight_calls.append(payload)
            if preflight_override["payload"] is not None:
                return route.fulfill(json=preflight_override["payload"])
            spec = workflow["spec"]
            seats = [
                dict(
                    step_id=step["id"],
                    role=step["role"],
                    requested_provider="codex",
                    provider="codex",
                    model=None,
                    available=True,
                    action="run",
                    substituted_from=None,
                    blocked_by=[],
                    warning=None,
                )
                for step in spec["steps"]
            ]
            return route.fulfill(json=dict(
                ok=True,
                workflow_name=spec["name"],
                seats=seats,
                warnings=[],
                runnable=True,
            ))
        if path.endswith("/workflows/retry-step"):
            retry_step_calls.append(payload)
            if retry_workflow_state["on"]:
                retry_workflow_state["retried"] = True
                retry_workflow_state["pending_graphs"] = 1
            return route.fulfill(json=dict(ok=True))
        if path.endswith("/api/looking"):  # sent whenever the window comes to the front
            return route.fulfill(json=dict(ok=True))
        posts.append((path, payload))
        if answered := re.search(r"/api/decisions/(\d+)$", path):
            # The page asks for the list again at any moment, so it loses a decision only now.
            waiting_decisions[:] = [one for one in waiting_decisions if one["id"] != int(answered[1])]
        if path.endswith("/api/onboarding"):
            onboarding_state["complete"] = bool((payload or {}).get("complete"))
            onboarding_state["mode"] = (payload or {}).get("mode") or "basic"
            data = dict(ok=True, **onboarding_state)
        if path.endswith("/api/mcp/test"):
            name = (payload or {}).get("name")
            if name == "broken" or "broken" in str(name):
                data = dict(ok=False, error="spawn failed: package not found")
            else:
                data = dict(ok=True, tools=[
                    dict(name="read_file", description="Read a file from disk"),
                    dict(name="write_file", description="Write a file to disk"),
                ])
        if path.endswith("/api/mcp"):
            action = (payload or {}).get("action")
            name = (payload or {}).get("name")
            if action == "add":
                if mcp_state["fail_add"] or any(s["name"] == name for s in mcp_state["servers"]):
                    return route.fulfill(status=400, json=dict(error="MCP server already exists"))
                mcp_state["servers"].append(dict(
                    name=name,
                    transport=(payload or {}).get("transport") or "stdio",
                    command=(payload or {}).get("command") or "",
                    args=list((payload or {}).get("args") or []),
                    url=(payload or {}).get("url") or None,
                    enabled=True, disabled=False, source="project", trusted=True,
                ))
                data = dict(ok=True)
            elif action == "toggle":
                for srv in mcp_state["servers"]:
                    if srv["name"] == name:
                        srv["enabled"] = bool((payload or {}).get("enabled"))
                        srv["disabled"] = not srv["enabled"]
                data = dict(ok=True)
            elif action == "remove":
                mcp_state["servers"] = [srv for srv in mcp_state["servers"] if srv["name"] != name]
                data = dict(ok=True)
            else:
                return route.fulfill(status=400, json=dict(error="unknown mcp action"))
        if path.endswith("/api/endpoints"):
            data = dict(profiles=[dict(id=payload["id"], base_url=payload["base_url"], model=payload["model"])])
        if path.endswith("/api/keys"):
            prov = (payload or {}).get("provider")
            if (payload or {}).get("clear"):
                keys_state[prov].update(status="Not set", configured=False)
                for item in providers_state:
                    if item["id"] == prov:
                        item.update(available=False, live=False, status="API key missing",
                                    auth_source="none")
                data = dict(ok=True, provider=prov, cleared=True)
            else:
                keys_state[prov].update(status="Keychain", configured=True)
                for item in providers_state:
                    if item["id"] == prov:
                        item.update(available=True, live=True, status="API key set",
                                    auth_source="keychain")
                data = dict(ok=True, provider=prov, saved=True)
        if path.endswith("/api/providers/verify"):
            prov = (payload or {}).get("provider")
            verify_calls.append(prov)
            for item in providers_state:
                if item["id"] == prov and prov == "antigravity":
                    item.update(available=True, live=True, status="Connected · OAuth", auth_source="oauth")
            data = dict(ok=True, provider=prov, providers=providers_state)
        if path.endswith("/api/providers/login"):
            prov = (payload or {}).get("provider")
            login_calls.append(prov)
            command = next((item["login_command"] for item in providers_state if item["id"] == prov), "")
            data = dict(ok=True, launched=machine["terminal"], command=command,
                        message=f"Terminal opened for {prov}. Finish the sign-in, then check again."
                        if machine["terminal"] else "Run this command in a terminal, then choose Check again.")
        if "/diff-review" in path:
            fp = (payload or {}).get("file_path")
            hid = (payload or {}).get("hunk_id")
            dec = (payload or {}).get("decision")
            if dec:
                if hid:
                    diff_review_state["hunk_decisions"][hid] = dec
                elif fp:
                    diff_review_state["file_decisions"][fp] = dec
                diff_review_state["updated_at_ms"] = NOW
            data = dict(state=diff_review_state, summary=compute_diff_review_summary())
        if path.endswith("/retrospective/save"):
            new_id = len(memories_state) + 10
            retrospective_saved.append(path)
            memories_state.append(dict(
                id=new_id, project_root="/work/dingo", run_id="zephyr",
                kind="gotcha", title="Retry storm on reconnect",
                body="Verify queue idempotency after reconnect.",
                tags=["retrospective"], files=[], pinned=False,
                created_at_ms=NOW, updated_at_ms=NOW,
            ))
            data = dict(ok=True, id=new_id)
        if path.endswith(("/workflows/sample/save", "/workflows/sample/revert")):
            assert payload["project_root"] == "/work/dingo"
            assert payload["expected_revision"] == workflow["revision"]
            if path.endswith("/save"):
                assert payload["copy_to_project"] is True
                spec = payload["spec"]
            else:
                assert payload["version"] == "initial"
                spec = template
            workflow["versions"].insert(0, dict(id=workflow["revision"], saved_at_ms=NOW,
                                                description=workflow["spec"]["description"]))
            workflow.update(source="project", revision=str(len(workflow["versions"])), spec=spec)
            data = workflow
        if path.endswith("/follow"):
            runs[1]["status"] = "running"
        if path.endswith("/rewind"):
            data = dict(
                ok=True,
                run_id="zephyr",
                commit_sha="abc12345",
                label="turn " + str((payload or {}).get("steps", 1)),
            )
        if path.endswith("/settings") and len(runs) > 1:
            rm = payload.get("role_model") or {}
            if payload.get("run_id") and "effort" in payload:
                runs[1]["routing"]["effort"] = payload["effort"]
            if rm.get("role") in (None, "alpha"):
                runs[1]["routing"]["model"] = rm.get("model")
                if rm.get("provider"):
                    runs[1]["routing"]["provider"] = rm.get("provider")
        if path.endswith("/skills"):
            pinned = payload.get("pinned") or []
            disabled = payload.get("disabled") or []
            skills_state["pinned"] = pinned
            skills_state["disabled"] = disabled
            for s in skills_state["skills"]:
                s["pinned"] = s["name"] in pinned
                s["priority"] = (pinned.index(s["name"]) + 1) if s["pinned"] else None
                s["disabled"] = s["name"] in disabled
            skills_state["prompt_preview"] = "Priority skills for this project:\n" + "\n".join(f"- {n}" for n in pinned)
            data = skills_state
        if path.endswith("/api/skills/delete"):
            name = str((payload or {}).get("name") or "")
            found = next(
                (s for s in skills_state["skills"] if s["name"].lower() == name.lower()),
                None,
            )
            if found is None:
                return route.fulfill(status=404, json=dict(error="skill not found"))
            skills_state["skills"] = [s for s in skills_state["skills"] if s is not found]
            lower = found["name"].lower()
            skills_state["pinned"] = [
                n for n in skills_state["pinned"] if n.lower() != lower
            ]
            skills_state["disabled"] = [
                n for n in skills_state["disabled"] if n.lower() != lower
            ]
            pinned_lower = [n.lower() for n in skills_state["pinned"]]
            disabled_lower = [n.lower() for n in skills_state["disabled"]]
            for s in skills_state["skills"]:
                key = s["name"].lower()
                s["pinned"] = key in pinned_lower
                s["priority"] = (pinned_lower.index(key) + 1) if s["pinned"] else None
                s["disabled"] = key in disabled_lower
            skills_state["prompt_preview"] = "Priority skills for this project:\n" + "\n".join(
                f"- {n}" for n in skills_state["pinned"]
            )
            deleted_dir = "/work/dingo/.dingo/skills/" + found["name"]
            data = dict(skills_state)
            data.update(
                ok=True,
                deleted=found["name"],
                path=deleted_dir,
                project_root=skills_state["project_root"],
            )
        if path.endswith("/api/skills/explore"):
            if skill_candidates_state["explore_batches"]:
                skill_candidates_state["items"].extend(skill_candidates_state["explore_batches"].pop(0))
            data = dict(
                ok=True,
                started=True,
                status="started",
                project_root=(payload or {}).get("project_root", "/work/dingo"),
            )
        if path.endswith("/api/skills/candidates/approve"):
            cid = (payload or {}).get("id")
            found = next((c for c in skill_candidates_state["items"] if c["id"] == cid), None)
            if found is None:
                return route.fulfill(status=404, json=dict(error="skill candidate not found"))
            skill_candidates_state["items"] = [
                c for c in skill_candidates_state["items"] if c["id"] != cid
            ]
            written_path = "/work/dingo/.dingo/skills/" + found["slug"] + "/SKILL.md"
            skill_candidates_state["approved"].append(
                dict(id=cid, slug=found["slug"], path=written_path)
            )
            data = dict(
                ok=True,
                id=cid,
                slug=found["slug"],
                path=written_path,
                project_root="/work/dingo",
                candidates=skill_candidates_state["items"],
            )
        if path.endswith("/api/skills/candidates/reject"):
            cid = (payload or {}).get("id")
            found = next((c for c in skill_candidates_state["items"] if c["id"] == cid), None)
            if found is None:
                return route.fulfill(status=404, json=dict(error="skill candidate not found"))
            skill_candidates_state["items"] = [
                c for c in skill_candidates_state["items"] if c["id"] != cid
            ]
            skill_candidates_state["rejected"].append(cid)
            data = dict(
                ok=True,
                id=cid,
                removed=found["slug"],
                project_root="/work/dingo",
                candidates=skill_candidates_state["items"],
            )
        if path.endswith("/skills/recommend"):
            task = (payload or {}).get("task", "")
            data = dict(
                project_root="/work/dingo",
                task=task,
                recommendations=[
                    dict(
                        name="tdd",
                        description="Test-driven development workflow",
                        scope="project",
                        score=42,
                        reasons=["Name matches: tdd", "Description matches: test"],
                        matched_terms=["tdd", "test"],
                        pinned=False,
                    )
                ] if task else [],
            )
        if "/api/memory/" in path and path.endswith("/update"):
            mem_id = int(path.split("/api/memory/")[1].split("/")[0])
            for m in memories_state:
                if m["id"] == mem_id:
                    m.update(
                        title=payload.get("title", m["title"]),
                        body=payload.get("body", m["body"]),
                        kind=payload.get("kind", m["kind"]),
                        tags=payload.get("tags", m["tags"]),
                        files=payload.get("files", m["files"]),
                        pinned=payload.get("pinned", m["pinned"]),
                    )
                    data = dict(ok=True, memory=m)
                    break
        if "/api/memory/" in path and path.endswith("/delete"):
            mem_id = int(path.split("/api/memory/")[1].split("/")[0])
            memories_state[:] = [m for m in memories_state if m["id"] != mem_id]
            data = dict(ok=True, id=mem_id)
        if path.endswith("/maintenance/run"):
            cid = (payload or {}).get("check_id")
            results = []
            for it in maintenance_state:
                if cid and it["check"]["id"] != cid:
                    continue
                res = dict(
                    check_id=it["check"]["id"],
                    check_name=it["check"]["name"],
                    category=it["check"]["category"],
                    command=it["check"]["command"],
                    passed=True,
                    exit_code=0,
                    duration_ms=42,
                    summary="passed in 42ms",
                    output_tail="ok: all checks passed",
                    ran_at_ms=NOW,
                )
                it["last_result"] = res
                it["due"] = False
                results.append(res)
            data = dict(ok=True, results=results, items=maintenance_state)
    elif path.endswith("/workflows/sample"):
        assert "project_root=%2Fwork%2Fdingo" in url
        data = workflow
    elif fail_memory["on"] and path.endswith("/memory"):
        return route.fulfill(status=500, json=dict(error="memory database unavailable"))
    elif fail_maintenance["on"] and path.endswith("/maintenance"):
        return route.fulfill(status=500, json=dict(error="maintenance registry unavailable"))
    elif path.endswith("/memory"):
        assert "notes=true" in route.request.url
        data = dict(project_root="/work/dingo", headline_limit=12,
                    memories=[m for m in memories_state if m["kind"] != "handoff"])
    elif path.endswith("/maintenance"):
        data = dict(
            project_root="/work/dingo",
            config_path="/work/dingo/.dingo/maintenance.toml",
            has_config=False,
            items=maintenance_state,
            history=[],
        )
    elif path.endswith("/api/skills/candidates"):
        data = dict(project_root="/work/dingo", candidates=skill_candidates_state["items"])
    elif path.endswith("/skills"):
        data = skills_state
    elif path.endswith("/files"):
        data = dict(files=["crates/dingo-cli/src/web.rs", "crates/dingo-core/src/hooks.rs", "docs/backlog.md"])
    elif path.endswith("/agent-commands"):
        commands = [dict(name="Fruit", description="Says a fruit"), dict(name="compact", description="Of the agent")]
        data = {agent: commands for agent in ("claude", "codex", "opencode")}
    elif path.endswith("/endpoints"):
        data = dict(profiles=[])
    elif path.endswith("/quota"):
        data = dict(
            fetched_at_ms=NOW,
            providers=[
                dict(
                    provider="claude",
                    windows=[dict(label="Weekly", used_pct=82, remaining_pct=18, reset_at="Dec 17")],
                    models=[],
                    summary=None,
                    local_5h=dict(runs=3, input_tokens=12000, output_tokens=3400, cache_read_tokens=4000),
                    local_7d=dict(runs=18, input_tokens=92000, output_tokens=21000, cache_read_tokens=30000),
                    error=None,
                ),
                dict(
                    provider="opencode",
                    windows=[dict(label="month", used_pct=57, remaining_pct=43, reset_at="Jan 9")],
                    models=[],
                    summary=None,
                    local_5h=dict(runs=0, input_tokens=0, output_tokens=0, cache_read_tokens=0),
                    local_7d=dict(runs=0, input_tokens=0, output_tokens=0, cache_read_tokens=0),
                    error=None,
                ),
                dict(
                    provider="antigravity",
                    windows=[],
                    models=[dict(id="gemini-4-hydrogen-high", display_name="Gemini 4 Hydrogen", remaining_pct=80, reset_at="4h")],
                    summary=None,
                    local_5h=dict(runs=5, input_tokens=24000, output_tokens=8000, cache_read_tokens=0),
                    local_7d=dict(runs=12, input_tokens=64000, output_tokens=19000, cache_read_tokens=0),
                    error=None,
                ),
            ],
        )
    elif path.endswith("/backlog"):
        data = dict(
            exists=True,
            path="docs/backlog.md",
            open_count=2,
            done_count=10,
            items=[
                dict(section="P1", title="Cost Dashboard", detail="Token breakdown", done=False, line=49),
                dict(section="P1", title="Command Palette", detail="Quick search", done=False, line=51),
                dict(section="P0", title="Agent Recovery", detail="Done", done=True, line=31),
            ],
        )
    elif path.endswith("/runs"):
        data = dict(runs=runs)
    elif path.endswith("/status"):
        data = dict(daemon_running=True, cwd="/work/dingo", permission_mode="auto", git_hash="629a8a8",
                    pending_approvals=pending_approvals, waiting_decisions=waiting_decisions, **status_state)
    elif path.endswith("/config"):
        data = dict(
            workflows=[dict(name="sample", description=workflow["spec"]["description"],
                            dependencies=[dict(id=s["id"], role=s["role"], needs=s["depends_on"])
                                          for s in workflow["spec"]["steps"]])],
            provider_ids=["codex", "claude", "opencode", "ollama", "anthropic", "openai", "antigravity"],
            key_store=machine["key_store"],
            provider_names=[
                dict(id=id, name=name, label=name, env_var=env, same_as=twin)
                for id, name, env, twin in [
                    ("claude", "Claude", None, None), ("codex", "Codex", None, None),
                    ("opencode", "OpenCode", None, None), ("agy", "Antigravity", None, None),
                    ("claude-oauth", "Claude", None, "claude"), ("antigravity", "Antigravity", None, "agy"),
                    ("anthropic", "Anthropic", "ANTHROPIC_API_KEY", None), ("openai", "OpenAI", "OPENAI_API_KEY", None),
                    ("openrouter", "OpenRouter", "OPENROUTER_API_KEY", None), ("deepseek", "DeepSeek", "DEEPSEEK_API_KEY", None),
                    ("refuseless", "Refuseless", "REFUSELESS_API_KEY", None), ("ollama", "Ollama", None, None)]
            ],
            provider_modes=[
                dict(provider="claude", label="Claude", mode="auto", modes=[
                    dict(id="auto", label="Auto", about="Claude checks each step itself."),
                    dict(id="full", label="Full access", about="Never asks.")]),
                dict(provider="opencode", label="OpenCode", mode="auto", modes=[
                    dict(id="auto", label="OpenCode's own rules", about="Asks what your settings say."),
                    dict(id="ask", label="Ask for approval", about="Asks before it edits a file.")]),
            ],
            role_routing=dict(
                alpha=dict(provider="codex", model="gpt-6.3-astra"),
                hunter=dict(provider="codex", model=None),
                watchdog=dict(provider="claude", model=None),
                scout=dict(provider="codex", model=None),
                learner=dict(provider="codex", model=None),
            ),
            souls=[
                dict(name="deepdiver", label="Deepdiver", tagline="Root-cause investigation",
                     triggers=["derinlemesine", "deep dive"], effort="high", risk="balanced",
                     source="built-in", instructions="Investigate thoroughly before editing."),
                dict(name="sprinter", label="Sprinter", tagline="Fast minimal diff",
                     triggers=["hemen yap", "just a quick fix"], effort="low", risk="conservative",
                     source="built-in", instructions="Keep the diff minimal."),
            ],
        )
    elif path.endswith("/api/onboarding"):
        data = dict(onboarding_state)
    elif path.endswith("/api/update"):
        update_calls.append(url)
        data = dict(update_state)
    elif path.endswith("/api/mcp"):
        if mcp_state["fail_get"]:
            data = dict(error="mcp backend unreachable")
        else:
            data = dict(
                project_root="/work/dingo",
                config_path="/work/dingo/.mcp.json",
                servers=mcp_state["servers"],
            )
    elif path.endswith("/api/keys"):
        data = dict(keys=list(keys_state.values()))
    elif path.endswith("/providers"):
        data = dict(providers=providers_state)
    elif path.endswith("/api/merge-queue"):
        data = dict(candidates=merge_candidates)
    elif path.endswith("/details"):
        checkpoints = []
        if "/runs/zephyr/" in path:
            checkpoints = [
                dict(id=4, run_id="zephyr", turn_seq=4, ref_name="refs/dingo/checkpoints/zephyr/4",
                     commit_sha="44444444", label="turn 4", exec_dir="/tmp/zephyr", created_at_ms=NOW - 3000),
                dict(id=3, run_id="zephyr", turn_seq=3, ref_name="refs/dingo/checkpoints/zephyr/3",
                     commit_sha="33333333", label="turn 3", exec_dir="/tmp/zephyr", created_at_ms=NOW - 4000),
                dict(id=2, run_id="zephyr", turn_seq=2, ref_name="refs/dingo/checkpoints/zephyr/2",
                     commit_sha="22222222", label="turn 2", exec_dir="/tmp/zephyr", created_at_ms=NOW - 5000),
                # Recorded before Dingo tracked directories, so its files cannot be restored.
                dict(id=1, run_id="zephyr", turn_seq=1, ref_name="refs/dingo/checkpoints/zephyr/1",
                     commit_sha="11111111", label="turn 1", created_at_ms=NOW - 6000),
            ]
        data = dict(run_id="zephyr", verifications=[], todos=[], checkpoints=checkpoints)
    elif path.endswith("/events"):
        if "after=" in url:
            after_seq = int(url.split("after=", 1)[1].split("&", 1)[0])
            data = dict(events=[e for e in events if e["seq"] > after_seq], truncated=False)
        else:
            data = dict(events=events, truncated=False)
    elif path.endswith("/workflow"):
        if "/runs/zephyr/workflow" in path and retry_workflow_state["on"]:
            retried = retry_workflow_state["retried"]
            if retried and retry_workflow_state["pending_graphs"] > 0:
                retry_workflow_state["pending_graphs"] -= 1
                retried = False
            data = dict(workflow=dict(
                id="wf-retry",
                workflow_name="sample",
                task="Fix the failing step",
                status="running" if retried else "failed",
                created_at_ms=NOW - 8_000,
                finished_at_ms=None if retried else NOW - 2_000,
                steps=[
                    dict(step_id="plan", role="scout", depends_on=[], wave=0, ord=0,
                         status="completed", run_id="terra",
                         queued_at_ms=NOW - 8_000, started_at_ms=NOW - 7_800, finished_at_ms=NOW - 6_000,
                         wait_ms=200, run_ms=1_800, error=None),
                    dict(step_id="audit", role="hunter", depends_on=["plan"], wave=1, ord=1,
                         status="running" if retried else "failed",
                         run_id="aegis" if not retried else "atlas",
                         queued_at_ms=NOW - 5_800, started_at_ms=NOW - 5_600,
                         finished_at_ms=None if retried else NOW - 2_500,
                         wait_ms=200, run_ms=0 if retried else 3_100,
                         error=None if retried else "provider session expired"),
                    dict(step_id="merge", role="hunter", depends_on=["audit"], wave=2, ord=2,
                         status="pending" if retried else "skipped", run_id=None,
                         queued_at_ms=NOW - 8_000, started_at_ms=None, finished_at_ms=None,
                         wait_ms=0, run_ms=0, error=None),
                ],
            ))
        elif "/runs/zephyr/workflow" in path:
            data = dict(workflow=dict(
                id="wf-live-1",
                workflow_name="council",
                task="Verify reconnects",
                status="running",
                created_at_ms=NOW - 10_000,
                finished_at_ms=None,
                steps=[
                    dict(step_id="plan", role="scout", depends_on=[], wave=0, ord=0,
                         status="completed", run_id="terra",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 9_800, finished_at_ms=NOW - 7_800,
                         wait_ms=200, run_ms=2_000, error=None),
                    dict(step_id="audit_a", role="watchdog", depends_on=["plan"], wave=1, ord=1,
                         status="completed", run_id="aegis",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 7_600, finished_at_ms=NOW - 4_600,
                         wait_ms=2_400, run_ms=3_000, error=None),
                    dict(step_id="audit_b", role="watchdog", depends_on=["plan"], wave=1, ord=2,
                         status="running", run_id="atlas",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 7_500, finished_at_ms=None,
                         wait_ms=2_500, run_ms=7_500, error=None),
                    dict(step_id="merge", role="hunter", depends_on=["audit_a", "audit_b"], wave=2, ord=3,
                         status="pending", run_id=None,
                         queued_at_ms=NOW - 10_000, started_at_ms=None, finished_at_ms=None,
                         wait_ms=10_000, run_ms=0, error=None),
                ],
            ))
        else:
            data = dict(workflow=None)
    elif path.endswith("/diff-review"):
        data = dict(files=diff_review_files, state=diff_review_state, summary=compute_diff_review_summary())
    elif path.endswith("/retrospective"):
        data = dict(
            proposal=dict(
                run_id="zephyr",
                display_name="Zephyr",
                status="completed",
                title="Retry storm during reconnect",
                summary="Observed 1 tool retry before queue stabilized.",
                issues=[dict(kind="tool_retry", detail="read retried twice on src/server.rs", tool_name="read", seq=4)],
                resolution="Queue deduplicated by message_id.",
                lessons=["Keep message_id idempotent across daemon restarts."],
                suggested_tags=["retrospective", "reconnect", "role:alpha"],
                worth_saving=True,
            ),
            markdown="## Retry storm during reconnect\n",
        )
    elif path.endswith("/costs"):
        is_proj = "project_root=" in url
        data = dict(
            total_runs=2 if is_proj else 5,
            total_input_tokens=45_000 if is_proj else 120_000,
            total_output_tokens=12_000 if is_proj else 34_000,
            total_cache_read_tokens=8_000 if is_proj else 18_000,
            total_cache_write_tokens=1_500 if is_proj else 3_000,
            total_estimated_usd=1.42 if is_proj else 3.85,
            by_project=[
                dict(key="/work/dingo", label="dingo", runs=2, input_tokens=45_000, output_tokens=12_000, cache_read_tokens=8_000, cache_write_tokens=1_500, total_tokens=66_500, estimated_usd=1.42),
            ] + ([] if is_proj else [
                dict(key="/work/infra", label="infra", runs=3, input_tokens=75_000, output_tokens=22_000, cache_read_tokens=10_000, cache_write_tokens=1_500, total_tokens=108_500, estimated_usd=2.43),
            ]),
            by_model=[
                dict(key="gpt-6.3-astra", label="gpt-6.3-astra", runs=2 if is_proj else 5, input_tokens=45_000, output_tokens=12_000, cache_read_tokens=8_000, cache_write_tokens=1_500, total_tokens=66_500, estimated_usd=1.42 if is_proj else 3.85),
            ],
            by_agent=[
                dict(key="alpha", label="alpha", runs=1, input_tokens=30_000, output_tokens=8_000, cache_read_tokens=5_000, cache_write_tokens=1_000, total_tokens=44_000, estimated_usd=0.95),
            ],
            by_provider=[
                dict(key="codex", label="codex", runs=2 if is_proj else 5, input_tokens=45_000, output_tokens=12_000, cache_read_tokens=8_000, cache_write_tokens=1_500, total_tokens=66_500, estimated_usd=1.42 if is_proj else 3.85),
            ],
            top_runs=[
                dict(run_id="zephyr", display_name="Zephyr", project_root="/work/dingo", provider="codex", model="gpt-6.3-astra", role_name="alpha", input_tokens=30_000, output_tokens=8_000, cache_read_tokens=5_000, cache_write_tokens=1_000, estimated_usd=0.95, pricing_source="model_match"),
            ],
        )
    elif path.endswith("/performance"):
        is_proj = "project_root=" in url
        data = dict(
            total_runs=2 if is_proj else 5,
            by_task_and_agent=[
                dict(key="bugfix:codex:gpt-6.3-astra", provider="codex", model="gpt-6.3-astra", task_kind="bugfix", total_runs=2 if is_proj else 4, succeeded_runs=2 if is_proj else 3, failed_runs=0 if is_proj else 1, cancelled_runs=0, success_rate=1.0 if is_proj else 0.75, avg_duration_ms=14_000, median_duration_ms=12_500, avg_tokens=18_500, avg_estimated_usd=0.71, composite_score=91.4 if is_proj else 78.2),
            ],
            by_agent=[
                dict(key="codex:gpt-6.3-astra", provider="codex", model="gpt-6.3-astra", task_kind="all", total_runs=2 if is_proj else 5, succeeded_runs=2 if is_proj else 4, failed_runs=0 if is_proj else 1, cancelled_runs=0, success_rate=1.0 if is_proj else 0.8, avg_duration_ms=15_000, median_duration_ms=13_000, avg_tokens=20_000, avg_estimated_usd=0.75, composite_score=90.0 if is_proj else 82.0),
            ],
        )
    elif path.endswith("/diff"):
        if "summary=1" in url:
            data = dict(files=files)
        else:
            patches.append(path)
            data = dict(diff=patch)
    route.fulfill(json=data)


def forget_requests():
    """At the end of a test, because the next one counts its own requests."""
    for log in (posts, patches, uploads, update_calls):
        log.clear()


def refresh(page):
    """The R shortcut and the service menu both end here; it works from any page."""
    page.evaluate("document.getElementById('refresh-btn').click()")


def open_settings(page):
    """Settings sits at the foot of the sidebar, which narrow windows fold away."""
    if not page.locator("#settings-btn").is_visible():
        page.click("#show-left-btn")
    page.click("#settings-btn")


def to_chat(page):
    """Back to the open session: its Chat tab, or its row in the list when a page is open."""
    if page.locator("#pane-chat").is_visible():
        return
    tab = page.locator("#tab-chat")
    (tab if tab.is_visible() else page.locator(".run-row.selected")).click()
    expect(page.locator("#pane-chat")).to_be_visible()


def last_post(suffix):
    for path, payload in reversed(posts):
        if path.endswith(suffix):
            return path, payload
    raise AssertionError(f"no POST matching {suffix}")


def check_auth_modal(page):
    get = page.locator
    saved_providers = [dict(p) for p in providers_state]
    # Settings page owns providers/logins and carries the live ready-count badge.
    open_settings(page)
    expect(get("#settings-page")).to_be_visible()
    expect(get("#auth-badge")).to_be_visible()
    expect(get("#auth-badge")).to_have_text("3")
    page.click("#auth-btn")
    expect(get("#settings-pane-providers")).to_be_visible()
    expect(get("#auth-modal")).to_be_visible()
    expect(get("#auth-modal .auth-card")).to_have_count(6)
    page.click("#endpoint-profiles summary")
    get("#endpoint-preset").select_option("groq")
    expect(get("#endpoint-url")).to_have_value("https://api.groq.com/openai/v1")
    expect(get("#endpoint-env")).to_contain_text("DINGO_GROQ_API_KEY")
    get("#endpoint-model").fill("vendor/code")
    get("#endpoint-form button").click()
    expect(get("#toast-host")).to_contain_text("Profile saved")
    assert last_post("/api/endpoints")[1]["model"] == "vendor/code"
    page.click("#endpoint-profiles summary")

    # Ready providers come first and offer no sign-in of their own.
    expect(get("#auth-list .auth-group")).to_have_text(["Connected", "Not connected"])
    expect(get('[data-auth-provider="codex"]').get_by_role("button")).to_have_text(["Manage"])

    # API key providers: masked input, show/hide, save to Keychain, remove.
    card = get('[data-auth-provider="anthropic"]')
    expect(card).to_contain_text("API key missing")
    expect(card.locator(".auth-key-input")).to_have_count(0)
    card.get_by_role("button", name="Add key").click()
    expect(card.locator(".auth-key-input")).to_be_focused()
    key_input = card.locator(".auth-key-input")
    expect(key_input).to_have_attribute("type", "password")
    card.get_by_role("button", name="Show", exact=True).click()
    expect(key_input).to_have_attribute("type", "text")
    card.get_by_role("button", name="Hide", exact=True).click()
    expect(key_input).to_have_attribute("type", "password")
    key_input.fill("sk-ant-test")
    card.get_by_role("button", name="Save key").click()
    expect(card).to_contain_text("Connected · macOS Keychain")
    expect(key_input).to_have_value("")
    assert last_post("/api/keys")[1] == {"provider": "anthropic", "api_key": "sk-ant-test"}
    card.get_by_role("button", name="Remove").click()
    expect(card).to_contain_text("API key missing")
    assert last_post("/api/keys")[1] == {"provider": "anthropic", "clear": True}

    # CLI & OAuth providers: launch sign-in, then re-check availability.
    cli = get('[data-auth-provider="antigravity"]')
    expect(cli).to_contain_text("Not logged in")
    cli.get_by_role("button", name="Sign in").click()
    expect(cli.locator(".auth-banner")).to_contain_text("Terminal opened for antigravity")
    expect(cli.locator(".auth-poll")).to_contain_text("every 3s")
    assert login_calls == ["antigravity"]
    cli.get_by_role("button", name="Check again").click()
    expect(cli).to_contain_text("Connected · OAuth")
    assert "antigravity" in verify_calls

    # Local providers offer the serve command instead of a broken sign-in.
    ollama = get('[data-auth-provider="ollama"]')
    ollama.locator(".auth-toggle").click()
    expect(ollama.locator(".auth-cmd")).to_have_text("ollama serve")
    expect(ollama.get_by_role("button", name="Copy the command")).to_be_visible()
    expect(ollama.get_by_role("button", name="Sign in")).to_have_count(0)
    expect(get("#auth-badge")).to_have_text("4")
    page.keyboard.press("Escape")
    expect(get("#auth-modal")).to_be_hidden()

    # A provider that is not connected leads straight to its own setup.
    page.click("#pick-pack")
    get('.pack-table [data-pack-role="hunter"] [data-cell="provider"]').click()
    get('.pop [data-provider="anthropic"]').click()
    expect(get(".pop:not(.bye)")).to_have_count(0)
    expect(get("#auth-modal")).to_be_visible()
    expect(get('[data-auth-provider="anthropic"]')).to_have_class(re.compile(r"is-focus"))
    expect(get('[data-auth-provider="anthropic"] .auth-key-input')).to_be_visible()
    page.keyboard.press("Escape")
    expect(get("#auth-modal")).to_be_hidden()

    # Slash command opens the same surface.
    page.fill("#main-input", "/login")
    page.press("#main-input", "Enter")
    expect(get("#auth-modal")).to_be_visible()
    page.keyboard.press("Escape")
    expect(get("#auth-modal")).to_be_hidden()

    # Command Palette entry.
    page.keyboard.press("Control+k")
    page.fill("#cmd-palette-input", "> Manage logins & API keys")
    page.press("#cmd-palette-input", "Enter")
    expect(get("#auth-modal")).to_be_visible()
    page.keyboard.press("Escape")
    expect(get("#auth-modal")).to_be_hidden()
    providers_state[:] = saved_providers
    posts.clear()


def check_workflow(page):
    page.click("#run-workflow-btn")
    expect(page.locator("#wf-preview")).to_contain_text("After plan")
    expect(page.locator("#wf-preflight")).to_contain_text("Live auth preflight")
    expect(page.get_by_test_id("workflow-preflight-seat-plan")).to_contain_text("Ready")
    expect(page.get_by_test_id("workflow-preflight-summary")).to_contain_text("2/2 seats runnable")
    expect(page.get_by_test_id("workflow-run")).to_be_enabled()
    page.fill("#wf-task", "Prepare release")
    page.click("#wf-tab-edit")
    expect(page.get_by_test_id("workflow-save")).to_have_text("Save as project copy")
    expect(page.get_by_test_id("workflow-validate-status")).to_contain_text("Valid DAG (2 waves)")
    expect(page.get_by_test_id("workflow-visual-graph").locator(".wf-dag-wave")).to_have_count(2)
    expect(page.get_by_test_id("workflow-visual-graph").locator('path[data-from="plan"][data-to="build"]')).to_have_count(1)
    # Interactive dependency toggle on graph: click plan (target), click build -> creates cycle plan<->build, disables Save.
    page.get_by_test_id("workflow-visual-graph").locator('[data-wf-graph-step="plan"]').click()
    page.get_by_test_id("workflow-visual-graph").locator('[data-wf-graph-step="build"]').click()
    expect(page.get_by_test_id("workflow-validate-status")).to_contain_text("Invalid workflow")
    expect(page.get_by_test_id("workflow-validate-status")).to_contain_text("cycle")
    expect(page.get_by_test_id("workflow-save")).to_be_disabled()
    # Click build again to remove the cyclic edge -> valid DAG restored and Save enabled.
    page.get_by_test_id("workflow-visual-graph").locator('[data-wf-graph-step="build"]').click()
    expect(page.get_by_test_id("workflow-validate-status")).to_contain_text("Valid DAG (2 waves)")
    expect(page.get_by_test_id("workflow-save")).to_be_enabled()
    # Deselect plan before continuing form edits.
    page.get_by_test_id("workflow-visual-graph").locator('[data-wf-graph-step="plan"]').click()
    page.get_by_label("Workflow description").fill("Release checklist")
    page.get_by_label("Step 1 ID").fill("prepare")
    page.get_by_label("Step 1 role").fill("watchdog")
    expect(page.locator(".wf-role-hint").first).to_have_text("Shows as Watchdog")
    # A custom role keeps its own name in the editor instead of becoming a built-in label.
    page.get_by_label("Step 1 role").fill("sonnet-role")
    expect(page.locator(".wf-role-hint").first).to_have_text("")
    page.get_by_label("Step 1 role").fill("watchdog")
    expect(page.locator('#wf-role-options option[value="Alpha"]')).to_have_count(1)
    expect(page.locator('#wf-role-options option[value="orchestrator"]')).to_have_count(0)
    expect(page.get_by_label("Step 2 prompt template")).to_have_value("Use {dep.prepare}")
    page.get_by_test_id("workflow-add-step").click()
    page.get_by_label("Step 3 role").fill("Alpha")
    page.get_by_label("Step 3 prompt template").fill("Review {prev_outputs}")
    page.get_by_label("Step 3 dependencies").select_option(["prepare", "build"])
    save_preflights = len(preflight_calls)
    page.get_by_test_id("workflow-save").click()
    expect(page.get_by_test_id("workflow-save")).to_have_text("Save changes")
    # Preflight refreshes from the saved template's seats instead of staying stale.
    expect(page.locator("#wf-preflight")).to_contain_text("3/3 seats runnable")
    assert len(preflight_calls) > save_preflights
    path, saved = posts.pop()
    assert path.endswith("/workflows/sample/save")
    steps = saved["spec"]["steps"]
    assert steps[0]["role"] == "watchdog"
    assert steps[1]["depends_on"] == ["prepare"] and steps[1]["isolated"]
    assert steps[1]["provider"] == "codex" and not steps[1]["no_review"]
    assert steps[1]["model"] == "gpt-6.3-astra", "the editor must not drop what it does not show"
    assert steps[2]["depends_on"] == ["prepare", "build"]
    assert steps[2]["role"] == "alpha"
    expect(page.get_by_label("Step 3 role")).to_have_value("Alpha")
    check_visible_role_names(page)
    page.click("#wf-tab-run")
    expect(page.locator("#wf-task")).to_have_value("Prepare release")
    expect(page.locator("#wf-preview")).to_contain_text("After prepare, build")
    page.click("#wf-tab-edit")
    page.get_by_test_id("workflow-restore-1").click()
    page.get_by_test_id("workflow-cancel-restore").click()
    assert not posts, posts
    page.get_by_test_id("workflow-restore-1").click()
    revert_preflights = len(preflight_calls)
    page.get_by_test_id("workflow-confirm-restore").click()
    expect(page.get_by_label("Workflow description")).to_have_value("Plan then build")
    assert posts.pop()[0].endswith("/workflows/sample/revert")
    expect(page.locator("#wf-preflight")).to_contain_text("2/2 seats runnable")
    assert len(preflight_calls) > revert_preflights
    expect(page.locator(".wf-step")).to_have_count(2)
    page.set_viewport_size(SMALLEST_WINDOW)
    assert page.locator("#modal-box").evaluate("box => box.scrollWidth <= box.clientWidth")
    page.get_by_label("Workflow description").fill("Keep this draft")
    # Simulate a different editor saving the same revision first.
    page.route("**/workflows/sample/save", lambda route: route.fulfill(
        status=409, json={"error": "Stale revision"}), times=1)
    page.get_by_test_id("workflow-save").click()
    expect(page.locator("#wf-edit-status")).to_contain_text("Stale revision")
    expect(page.get_by_label("Workflow description")).to_have_value("Keep this draft")
    # Chromium logs the intentional HTTP conflict.
    errors[:] = [e for e in errors if "Failed to load resource" not in e or "409" not in e]
    # Reloading asks in place, and backing out keeps the edits and the first message.
    page.get_by_test_id("workflow-reload").click()
    expect(page.locator("#wf-edit-status")).to_contain_text("discards your unsaved edits")
    page.get_by_test_id("workflow-reload-cancel").click()
    expect(page.locator("#wf-edit-status")).to_contain_text("Stale revision")
    expect(page.get_by_label("Workflow description")).to_have_value("Keep this draft")
    page.get_by_test_id("workflow-reload").click()
    page.get_by_test_id("workflow-reload-confirm").click()
    expect(page.get_by_label("Workflow description")).not_to_have_value("Keep this draft")
    page.set_viewport_size({"width": 1440, "height": 900})
    page.click("#wf-tab-run")
    expect(page.locator("#wf-preview")).to_contain_text("After plan")
    page.get_by_test_id("workflow-run").click()
    expect(page.locator("#modal-box")).to_be_hidden()
    path, run = posts.pop()
    assert path.endswith("/workflows/run") and run["workflow_name"] == "sample"
    assert run["task"] == "Prepare release" and run["project_root"] == "/work/dingo"
    assert preflight_calls and preflight_calls[-1]["workflow_name"] == "sample"


def check_workflow_preflight_and_retry(page):
    get = page.locator
    posts.clear()
    preflight_calls.clear()
    retry_step_calls.clear()
    page.fill("#main-input", "Ship the release checklist from chat")
    preflight_override["payload"] = dict(
        ok=True,
        workflow_name="sample",
        runnable=True,
        warnings=[
            "step 'build': codex is unavailable (not logged in); substituting fallback backend claude",
            "step 'review': claude is unavailable (logged out); no configured fallback backend is available, step will be skipped",
        ],
        seats=[
            dict(step_id="plan", role="scout", requested_provider="codex", provider="codex",
                 model=None, available=True, action="run", substituted_from=None,
                 blocked_by=[], warning=None),
            dict(step_id="build", role="hunter", requested_provider="codex", provider="claude",
                 model="claude-sonnet-5-5", available=True, action="substitute",
                 substituted_from="codex", blocked_by=[],
                 warning="step 'build': codex is unavailable (not logged in); substituting fallback backend claude"),
            dict(step_id="review", role="watchdog", requested_provider="claude", provider="claude",
                 model=None, available=False, action="skip", substituted_from=None,
                 blocked_by=[], warning="step 'review': claude is unavailable (logged out); no configured fallback backend is available, step will be skipped"),
        ],
    )
    try:
        page.click("#run-workflow-btn")
        expect(get("#modal-box")).to_be_visible()
        # The chat composer draft becomes the workflow task before launch.
        expect(get("#wf-task")).to_have_value("Ship the release checklist from chat")
        expect(get("#wf-preflight")).to_contain_text("Live auth preflight")
        expect(get("#wf-preflight")).to_contain_text("2/3 seats runnable")
        expect(get("#wf-preflight")).to_contain_text("1 skipped")
        warnings = get('[data-testid="workflow-preflight-warning"]')
        expect(warnings).to_have_count(2)
        expect(warnings.nth(0)).to_contain_text("substituting fallback backend claude")
        expect(get("#wf-preflight")).to_contain_text("no configured fallback backend")
        plan = get('[data-testid="workflow-preflight-seat-plan"]')
        build = get('[data-testid="workflow-preflight-seat-build"]')
        review = get('[data-testid="workflow-preflight-seat-review"]')
        expect(plan).to_contain_text("Ready")
        expect(plan).to_contain_text("codex")
        expect(build).to_contain_text("Substituted")
        expect(build).to_contain_text("codex → claude")
        expect(build).to_contain_text("claude-sonnet-5-5")
        expect(review).to_contain_text("Skipped")
        expect(review).to_contain_text("claude")
        expect(page.get_by_test_id("workflow-run")).to_be_visible()
        expect(page.get_by_test_id("workflow-run")).to_be_enabled()
        # Confirm the improved prompt before starting the workflow from chat.
        page.fill("#wf-task", "Ship the release checklist after confirming the improved prompt")
        page.get_by_test_id("workflow-run").click()
        expect(get("#modal-box")).to_be_hidden()
        path, run = last_post("/workflows/run")
        assert path.endswith("/workflows/run")
        assert run["workflow_name"] == "sample"
        assert run["task"] == "Ship the release checklist after confirming the improved prompt"
        assert run["project_root"] == "/work/dingo"
        assert run["parent_run_id"] == "zephyr"
        assert preflight_calls and preflight_calls[-1]["workflow_name"] == "sample"
        assert preflight_calls[-1]["project_root"] == "/work/dingo"
    finally:
        preflight_override["payload"] = None
        posts.clear()
    page.fill("#main-input", "")

    # Failed and skipped workflow steps offer an in-place retry that leaves completed steps alone.
    retry_workflow_state.update(on=True, retried=False)
    try:
        with page.expect_response(lambda r: "/api/runs/zephyr/workflow" in r.url):
            page.click("#tab-map")
        page.click("#map-source-workflow")
        audit = get('.map-node[data-wf-step="audit"]')
        expect(audit).to_be_visible()
        expect(audit).to_contain_text("provider session expired")
        retry_btn = get('[data-testid="workflow-retry-step-audit"]')
        expect(retry_btn).to_be_visible()
        expect(retry_btn).to_have_text("Retry step")
        expect(get('[data-testid="workflow-retry-step-plan"]')).to_have_count(0)
        expect(get('[data-testid="workflow-retry-step-merge"]')).to_have_text("Retry step")
        with page.expect_response(lambda r: "/api/runs/zephyr/workflow" in r.url):
            retry_btn.click()
        # The first refresh can still show the old failed step; the guard keeps the
        # action disabled until the backend marks the step running.
        expect(get('[data-testid="workflow-retry-step-audit"]')).to_be_disabled()
        expect(get('[data-testid="workflow-retry-step-audit"]')).to_have_text("Retrying…")
        expect(get('.map-node[data-wf-step="audit"]')).to_contain_text("running")
        expect(get('[data-testid="workflow-retry-step-audit"]')).to_have_count(0)
        assert retry_step_calls and retry_step_calls[-1] == {
            "run_id": "wf-retry",
            "step_id": "audit",
            "project_root": "/work/dingo",
        }
        assert len(retry_step_calls) == 1
        assert not any(path.endswith("/workflows/retry-step") for path, _ in posts)
        expect(get('.map-node[data-wf-step="plan"]')).to_contain_text("completed")
    finally:
        retry_workflow_state.update(on=False, retried=False, pending_graphs=0)
        to_chat(page)
        retry_step_calls.clear()


def check_workflow_retry_session_switch(browser):
    page = browser.new_page(viewport={"width": 1440, "height": 900})
    page.set_default_timeout(4000)
    errors = []
    keep_errors(page, errors, ("error", "warning"))
    get = page.locator
    page.clock.install()
    held_retry = []
    state = {"hold": True, "retried": False}
    zephyr_graph_requests = []
    vega_wf = dict(
        id="wf-vega",
        workflow_name="vega-flow",
        task="Stay on the new session",
        status="running",
        created_at_ms=NOW - 5_000,
        finished_at_ms=None,
        steps=[
            dict(
                step_id="vega_step", role="hunter", depends_on=[], wave=0, ord=0,
                status="running", run_id=None,
                queued_at_ms=NOW - 5_000, started_at_ms=NOW - 4_000, finished_at_ms=None,
                wait_ms=1_000, run_ms=0, error=None,
            )
        ],
    )

    def handler(route):
        request = route.request
        path = request.url.split("?")[0]
        if path.endswith("/api/workflows/retry-step"):
            retry_step_calls.append(request.post_data_json)
            state["retried"] = True
            if state["hold"]:
                held_retry.append(route)
                return
            return route.fulfill(json={"ok": True})
        if path.endswith("/api/runs/zephyr/workflow"):
            zephyr_graph_requests.append(request.url)
            retry_workflow_state["retried"] = state["retried"]
            retry_workflow_state["pending_graphs"] = 0
        if path.endswith("/api/runs/vega/workflow"):
            return route.fulfill(json={"workflow": vega_wf})
        respond(route)

    def choose_vega():
        page.click('[data-run-id="vega"]')
        expect(get(".run-title")).to_have_text("Vega")
        expect(get('.map-node[data-wf-step="vega_step"]')).to_be_visible()

    def choose_zephyr_retry_graph():
        with page.expect_response(lambda r: "/api/runs/zephyr/workflow" in r.url):
            page.click('[data-run-id="zephyr"]')
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get("#map-source-bar")).to_be_visible()
        page.click("#map-source-workflow")
        expect(get('.map-node[data-wf-step="audit"]')).to_contain_text("provider session expired")
        expect(get('[data-testid="workflow-retry-step-audit"]')).to_have_text("Retry step")

    retry_step_calls.clear()
    retry_workflow_state.update(on=True, retried=False, pending_graphs=0)
    page.route("**/*", handler)
    try:
        page.goto(PRIVATE_LINK)
        expect(get(".run-title")).to_have_text("Zephyr")
        with page.expect_response(lambda r: "/api/runs/zephyr/workflow" in r.url):
            page.click("#tab-map")
        page.click("#map-source-workflow")
        expect(get('.map-node[data-wf-step="audit"]')).to_contain_text("provider session expired")

        # Delayed retry POST resolves after switching sessions: its UI and graph
        # refresh must not reset Vega's workflow graph.
        page.click('[data-testid="workflow-retry-step-audit"]')
        expect(get('[data-testid="workflow-retry-step-audit"]')).to_have_text("Retrying…")
        choose_vega()
        before_stale = len(zephyr_graph_requests)
        held_retry.pop().fulfill(json={"ok": True})
        page.clock.run_for(500)
        expect(get("#toast-host")).not_to_contain_text("Retrying step audit")
        expect(get('.map-node[data-wf-step="vega_step"]')).to_be_visible()
        assert len(zephyr_graph_requests) == before_stale, zephyr_graph_requests
        page.clock.run_for(12000)
        expect(get('.map-node[data-wf-step="vega_step"]')).to_be_visible()
        assert len(zephyr_graph_requests) == before_stale, zephyr_graph_requests

        # Retry succeeds on Zephyr, then timers are left pending while switching:
        # the 450ms and 12s callbacks must not load Zephyr's graph for Vega.
        state.update(hold=False, retried=False)
        choose_zephyr_retry_graph()
        with page.expect_response(lambda r: "/api/runs/zephyr/workflow" in r.url):
            page.click('[data-testid="workflow-retry-step-audit"]')
        expect(get("#toast-host")).to_contain_text("Retrying step audit")
        page.click("#map-source-workflow")
        choose_vega()
        before_timers = len(zephyr_graph_requests)
        page.clock.run_for(500)
        expect(get('.map-node[data-wf-step="vega_step"]')).to_be_visible()
        assert len(zephyr_graph_requests) == before_timers, zephyr_graph_requests
        page.clock.run_for(12000)
        expect(get('.map-node[data-wf-step="vega_step"]')).to_be_visible()
        assert len(zephyr_graph_requests) == before_timers, zephyr_graph_requests
        assert not errors, errors
    finally:
        retry_workflow_state.update(on=False, retried=False, pending_graphs=0)
        retry_step_calls.clear()
        page.unroute("**/*", handler)
        page.close()


def check_workflow_graph_resilience(page):
    get = page.locator
    payload = {"body": None}

    def graph_response(route):
        route.fulfill(json=payload["body"])

    def workflow(wf_id, name, status, created, steps):
        return dict(
            id=wf_id,
            workflow_name=name,
            task="Check graph",
            status=status,
            created_at_ms=created,
            finished_at_ms=created + 5000 if status in ("completed", "failed") else None,
            steps=steps,
        )

    def step(step_id, depends_on, wave, ord_, status, run_ms, run_id=None,
             error=None, started=True):
        return dict(
            step_id=step_id,
            role="hunter",
            depends_on=depends_on,
            wave=wave,
            ord=ord_,
            status=status,
            run_id=run_id,
            queued_at_ms=NOW - 60_000,
            started_at_ms=NOW - 55_000 if started else None,
            finished_at_ms=NOW - 50_000 if started and status in ("completed", "failed") else None,
            wait_ms=1_000,
            run_ms=run_ms,
            error=error,
        )

    page.route("**/api/runs/zephyr/workflow", graph_response)
    try:
        # A failed workflow record must not lock the graph onto its old DAG; the
        # live Atlas/Terra subagent tree stays visible by default.
        failed_wf = workflow("wf-old", "mirage", "failed", NOW - 5_000, [
            step("old_plan", [], 0, 0, "failed", 1_000, run_id="aegis", error="watchdog rejected the patch"),
            step("old_merge", ["old_plan"], 1, 1, "skipped", 0, started=False),
        ])
        payload["body"] = {"workflow": failed_wf}
        page.click("#tab-map")
        expect(get("#map-source-bar")).to_be_visible()
        expect(get("#map-source-agents")).to_have_attribute("aria-pressed", "true")
        expect(get("#map-source-workflow")).to_have_attribute("aria-pressed", "false")
        expect(get("#map-nodes .map-node[data-wf-step]")).to_have_count(0)
        expect(get("#map-nodes .alpha-core")).to_have_count(1)
        expect(get("#map-nodes")).to_contain_text("Atlas")

        # The Workflow switch exposes the past DAG; skipped steps show an em dash.
        page.click("#map-source-workflow")
        expect(get("#map-source-workflow")).to_have_attribute("aria-pressed", "true")
        expect(get("#map-workflow-select")).to_be_visible()
        expect(get('.map-node[data-wf-step="old_plan"]')).to_contain_text("watchdog rejected the patch")
        expect(get('.map-node[data-wf-step="old_plan"] .wf-timing-pill.is-run')).to_contain_text("run 1s")
        expect(get('.map-node[data-wf-step="old_merge"] .wf-timing-pill.is-run')).to_have_text("run —")
        page.click("#map-source-agents")
        expect(get("#map-nodes .alpha-core")).to_have_count(1)
        expect(get("#map-nodes .map-node[data-wf-step]")).to_have_count(0)

        # Original workflow, past workflow and a new dynamic-height workflow.
        current_wf = workflow("wf-live-1", "council", "running", NOW - 20_000, [
            step("plan", [], 0, 0, "completed", 2_000, run_id="terra"),
            step("audit_a", ["plan"], 1, 1, "completed", 3_000, run_id="aegis"),
            step("audit_b", ["plan"], 1, 2, "running", 7_500, run_id="atlas"),
            step("merge", ["audit_a", "audit_b"], 2, 3, "pending", 0, started=False),
        ])
        past_one = workflow("wf-v1", "mirage-one", "failed", NOW - 300_000, [
            step("v1_step", [], 0, 0, "failed", 2_000, error="old failure"),
        ])
        past_two = workflow("wf-v2", "mirage-two", "completed", NOW - 200_000, [
            step("v2_step", [], 0, 0, "completed", 4_000),
        ])
        payload["body"] = {"workflow": past_two, "workflows": [past_two, past_one, current_wf]}
        page.click("#tab-map")
        page.click("#map-source-workflow")
        expect(get("#map-workflow-select")).to_be_visible()
        page.select_option("#map-workflow-select", "wf-v1")
        expect(get('.map-node[data-wf-step="v1_step"]')).to_be_visible()
        page.select_option("#map-workflow-select", "wf-v2")
        expect(get('.map-node[data-wf-step="v2_step"]')).to_be_visible()

        # Error rows can make cards taller than the base height; layout must use
        # the measured height so the next card never overlaps.
        tall_steps = [
            step("err", [], 0, 0, "failed", 1_234, error="long failure detail " * 8),
            step("after", [], 0, 1, "skipped", 9_999, started=False),
            step("later", ["err"], 1, 2, "completed", 4_000),
        ]
        tall_wf = workflow("wf-tall", "mirage-3", "failed", NOW - 10_000, tall_steps)
        payload["body"] = {"workflow": tall_wf}
        page.click("#tab-map")
        page.select_option("#map-workflow-select", "wf-tall")
        expect(get('.map-node[data-wf-step="err"]')).to_be_visible()
        geometry = page.evaluate("""() => {
          const err = document.querySelector('.map-node[data-wf-step="err"]');
          const after = document.querySelector('.map-node[data-wf-step="after"]');
          const later = document.querySelector('.map-node[data-wf-step="later"]');
          return {
            errHeight: err.offsetHeight,
            errBottom: err.getBoundingClientRect().bottom,
            afterTop: after.getBoundingClientRect().top,
            laterRun: later.querySelector('.wf-timing-pill.is-run').textContent,
            afterRun: after.querySelector('.wf-timing-pill.is-run').textContent,
            errRun: err.querySelector('.wf-timing-pill.is-run').textContent,
          };
        }""")
        assert geometry["errHeight"] > 118, geometry
        assert geometry["errBottom"] <= geometry["afterTop"] + 0.5, geometry
        assert geometry["errRun"] == "run 1.2s", geometry
        assert geometry["afterRun"] == "run —", geometry
        assert geometry["laterRun"] == "run 4s", geometry
    finally:
        page.unroute("**/api/runs/zephyr/workflow", graph_response)
        to_chat(page)


def fold(row, is_open):
    """Folds or unfolds a row of the session list. The list is drawn again with news, and a click in that moment is lost."""
    for _ in range(5):
        row.locator(".twist-btn").click()
        try:
            return expect(row).to_have_attribute("aria-expanded", "true" if is_open else "false", timeout=2000)
        except AssertionError:
            continue
    raise AssertionError(f"the row does not {'open' if is_open else 'close'}")


def check_approval_badge(page):
    badge = page.locator(".session-approval-badge")
    expect(badge).to_have_count(0)
    pending_approvals.append(dict(request_id="req-1", run_id="terra", tool_name="bash",
                                  summary="Allow this Codex command outside its sandbox once?",
                                  input_preview='{"command":"docker ps","cwd":"/work/other","reason":"See what runs","additionalPermissions":{"network":{"enabled":true}}}'))
    page.keyboard.press("r")
    expect(badge).to_have_count(1)
    # Fold the open session: the badge rolls up onto the parent row.
    zephyr = page.locator('.run-row[data-run-id="zephyr"]')
    fold(zephyr, False)
    expect(zephyr).to_have_attribute("data-pending-approvals", "1")
    expect(zephyr.locator(".session-approval-badge")).to_have_text("Needs you")
    expect(page.locator('.run-row[data-run-id="terra"]')).to_have_count(0)
    # A command does different things in another folder, or with the network.
    for said in ["docker ps", "Folder: /work/other", "Reason: See what runs", "Wants to use the network"]:
        expect(page.locator("#approvals-bar .approval-item")).to_contain_text(said)
    pending_approvals.append(dict(request_id="req-2", run_id="atlas", tool_name="write",
                                  summary="edit file"))
    page.keyboard.press("r")
    expect(zephyr).to_have_attribute("data-pending-approvals", "2")
    expect(zephyr.locator(".session-approval-badge")).to_have_text("Needs you (2)")
    # Expanded, each badge moves onto the row that owns the request.
    fold(zephyr, True)
    expect(zephyr.locator(".session-approval-badge")).to_have_count(0)
    expect(page.locator('.run-row[data-run-id="terra"] .session-approval-badge')).to_have_count(1)
    expect(page.locator('.run-row[data-run-id="atlas"]')).to_have_attribute("data-pending-approvals", "1")
    # A waiting agent shows it on its face too.
    expect(page.locator('.run-row[data-run-id="atlas"] .dg-av')).to_have_attribute("data-mood", "wait")
    bar = page.locator("#approvals-bar")
    expect(bar.locator("pre")).to_have_text(["docker ps", "edit file"])
    expect(bar).to_contain_text("outside its sandbox")
    for request_id, label in [("req-1", "Allow once"), ("req-2", "Deny")]:
        with page.expect_response(lambda response: response.url.endswith("/approvals/" + request_id)):
            bar.get_by_role("button", name=label, exact=True).first.click()
        assert posts.pop() == ("http://localhost/api/approvals/" + request_id, {"approved": label != "Deny"})
        pending_approvals.pop(0)
        page.keyboard.press("r")
        expect(bar.locator(".approval-item")).to_have_count(len(pending_approvals))
    page.keyboard.press("r")
    expect(badge).to_have_count(0)
    expect(page.locator("[data-pending-approvals]")).to_have_count(0)


def select_quote_text(locator, needle):
    """Select a text run inside a rendered message body."""
    found = locator.evaluate(
        """(body, needle) => {
          const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT);
          let node;
          while ((node = walker.nextNode())) {
            const start = node.textContent.indexOf(needle);
            if (start < 0) continue;
            const range = document.createRange();
            range.setStart(node, start);
            range.setEnd(node, start + needle.length);
            const selection = window.getSelection();
            selection.removeAllRanges();
            selection.addRange(range);
            return true;
          }
          return false;
        }""",
        needle,
    )
    assert found is True, needle


def check_quotes(page):
    get = page.locator
    quote_text = "The daemon records the message ID before dispatch."
    body = get("#timeline .msg-assistant .msg-body").filter(has_text="daemon records").first
    fab = get("#quote-fab")
    quotes = get("#composer-quotes")

    select_quote_text(body, quote_text)
    expect(fab).to_be_visible()
    expect(fab).to_have_text("Quote")
    # Clicking outside the floating button hides it without quoting anything.
    page.mouse.click(10, 10)
    expect(fab).to_be_hidden()
    select_quote_text(body, quote_text)
    expect(fab).to_be_visible()
    page.keyboard.press("Escape")
    expect(fab).to_be_hidden()

    select_quote_text(body, quote_text)
    expect(fab).to_be_visible()
    fab.click()
    expect(fab).to_be_hidden()
    expect(quotes).to_be_visible()
    chip = quotes.locator(".composer-quote")
    expect(chip).to_have_count(1)
    preview = chip.locator(".composer-quote-preview")
    expected = quote_text[:25] + "\u2026"
    expect(preview).to_have_text(expected)
    expect(chip).to_have_attribute("aria-expanded", "false")
    chip.click()
    expect(chip).to_have_attribute("aria-expanded", "true")
    expect(chip.locator(".composer-quote-full")).to_have_text(quote_text)
    expect(chip.locator(".composer-quote-full")).to_be_visible()
    expect(preview).to_be_hidden()
    chip.click()
    expect(chip).to_have_attribute("aria-expanded", "false")

    # A second selection with an inline note becomes its own paired chip.
    user_body = get("#timeline .msg-user .msg-body").filter(has_text="What happens if the daemon restarts?").first
    select_quote_text(user_body, "daemon restarts")
    expect(fab).to_be_visible()
    note_inp = get("#quote-note-input")
    expect(note_inp).to_be_visible()
    note_inp.click()
    note_inp.fill("Bunu retry testinde kontrol et")
    has_highlight = page.evaluate("Boolean(window.CSS && CSS.highlights && CSS.highlights.has('dingo-quote-selection'))")
    assert has_highlight is True, "yellow selection highlight must stay active while typing a quote note"
    note_inp.press("Enter")
    expect(fab).to_be_hidden()
    expect(get("#main-input")).to_be_focused()
    highlight_cleared = page.evaluate("Boolean(window.CSS && CSS.highlights && CSS.highlights.has('dingo-quote-selection'))")
    assert highlight_cleared is False, "yellow selection highlight must clear after committing quote"
    expect(quotes.locator(".composer-quote")).to_have_count(2)
    expect(quotes.locator(".composer-quote").nth(1).locator(".composer-quote-note")).to_contain_text("Bunu retry testinde kontrol et")

    # Queuing sends both quotes (with attached notes) even without extra composer text, or alongside it.
    page.fill("#main-input", "Quoted reply")
    page.click("#main-send-btn")
    expect(quotes).to_be_hidden()
    expect(get("#main-input")).to_have_value("")
    queued = get("#timeline .msg-user", has=get(".msg-wait"))
    expect(queued).to_have_count(1)
    expect(queued.first).to_contain_text(quote_text)
    expect(queued.first).to_contain_text("daemon restarts")
    expect(queued.first).to_contain_text("Bunu retry testinde kontrol et")
    expect(queued.first).to_contain_text("Quoted reply")
    queued.first.get_by_role("button", name="Remove").click()
    expect(queued).to_have_count(0)

    # Quote + note alone can be queued even when #main-input is empty.
    select_quote_text(user_body, "daemon restarts")
    note_inp.fill("Sadece alıntı notu")
    note_inp.press("Enter")
    expect(quotes.locator(".composer-quote")).to_have_count(1)
    page.click("#main-send-btn")
    expect(quotes).to_be_hidden()
    expect(queued).to_have_count(1)
    expect(queued.first).to_contain_text("Sadece alıntı notu")
    queued.first.get_by_role("button", name="Remove").click()
    expect(queued).to_have_count(0)


def check_chat_restore(page):
    get = page.locator
    page.click("#new-session-btn")
    expect(get("#floating-todo")).to_be_hidden()
    # The runs list already has the prompt, even if the events request fails.
    path = "**/api/runs/vega/events*"

    def offline(route):
        route.fulfill(json={"error": "offline"})

    page.route(path, offline)
    page.click('[data-run-id="vega"]')
    expect(get("#timeline .msg-user").first).to_contain_text("Restore the selected project")
    expect(get("#timeline")).to_contain_text("Unable to load messages")
    page.unroute(path, offline)
    long_chat = [
        dict(seq=i, role="user" if i % 20 == 0 else "alpha",
             event=dict(type="text_delta", text=f"Message {i} "), created_at_ms=NOW)
        for i in range(1, 2001)
    ]
    page.route(path, lambda r: r.fulfill(json={"events": [] if "after=" in r.request.url else long_chat}))
    refresh(page)
    last = get("#timeline .msg").last
    expect(last).to_contain_text("Message 2000")
    expect(last).to_be_in_viewport()
    page.click('#run-actions [aria-label="More actions"]')
    page.click('#run-actions [data-evfilter="errors"]')
    expect(get("#timeline")).to_contain_text("Nothing here for this filter.")
    expect(get("#chat-subbar")).to_contain_text("Only errors")
    page.click("#new-session-btn")
    page.unroute(path)
    page.route(path, offline)
    page.click('[data-run-id="vega"]')
    expect(get("#chat-subbar")).to_be_hidden()
    expect(last).to_contain_text("Message 2000")
    expect(last).to_be_in_viewport()
    page.unroute(path)
    page.click('[data-run-id="zephyr"]')
    expect(get("#floating-todo")).to_be_visible()


def check_session_switch_race(page):
    get = page.locator
    held = []
    race_ids = ("zephyr", "vega", "orion")

    def handler(route):
        url = route.request.url
        path = url.split("?")[0]
        if any(path.endswith("/api/runs/" + rid + "/events") for rid in race_ids):
            if "after=" in url:
                return route.fulfill(json={"events": [], "truncated": False})
            held.append(route)
            return
        respond(route)

    def take_held(run_id):
        for i, r in enumerate(held):
            if "/api/runs/" + run_id + "/events" in r.request.url:
                return held.pop(i)
        raise AssertionError(f"no held events request for {run_id}: {[r.request.url for r in held]}")

    zephyr_events = [dict(seq=1, role="alpha", event=dict(type="text_delta", text="Zephyr race message"), created_at_ms=NOW)]
    vega_events = [dict(seq=1, role="alpha", event=dict(type="text_delta", text="Vega race message"), created_at_ms=NOW)]
    orion_events = [dict(seq=1, role="alpha", event=dict(type="text_delta", text="Orion race message"), created_at_ms=NOW)]
    orion = next(r for r in runs if r["id"] == "orion")
    original_status = orion["status"]
    page.route("**/api/runs/*/events*", handler)
    try:
        # Reload clears the in-page event cache so priming is deterministic.
        page.evaluate("sessionStorage.setItem('dingo.session', 'zephyr')")
        held.clear()
        page.reload()
        expect(get("#timeline .chat-loading")).to_be_visible()
        take_held("zephyr").fulfill(json={"events": zephyr_events, "truncated": False})
        expect(get("#timeline")).to_contain_text("Zephyr race message")
        # Prime Vega cache with one held full fetch.
        page.click('[data-run-id="vega"]')
        expect(get("#timeline .chat-loading")).to_be_visible()
        take_held("vega").fulfill(json={"events": vega_events, "truncated": False})
        expect(get("#timeline")).to_contain_text("Vega race message")

        # A slow Orion load is superseded by selecting cached Zephyr; its late
        # response must not overwrite the visible transcript.
        page.click('[data-run-id="orion"]')
        page.click('[data-run-id="zephyr"]')
        stale = take_held("orion")
        stale.fulfill(json={"events": orion_events, "truncated": False})
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get("#timeline")).to_contain_text("Zephyr race message")
        expect(get("#timeline")).not_to_contain_text("Orion race message")

        # While Orion is loading, a poll that re-renders the chat must keep the
        # loading indicator instead of replacing the timeline with a blank pane.
        page.click('[data-run-id="orion"]')
        expect(get("#timeline .chat-loading")).to_be_visible()
        orion["status"] = "running"
        with page.expect_response(lambda r: "/api/runs?" in r.url):
            refresh(page)
        expect(get("#timeline .chat-loading")).to_be_visible()
        take_held("orion").fulfill(json={"events": orion_events, "truncated": False})
        expect(get("#timeline")).to_contain_text("Orion race message")
        expect(get("#timeline .chat-loading")).to_have_count(0)

        # Rapid A→B→A across cached sessions always ends on the last selection.
        page.click('[data-run-id="vega"]')
        page.click('[data-run-id="zephyr"]')
        page.click('[data-run-id="vega"]')
        expect(get(".run-title")).to_have_text("Vega")
        expect(get("#timeline")).to_contain_text("Vega race message")
        expect(get("#timeline")).not_to_contain_text("Zephyr race message")
        expect(get("#timeline .chat-loading")).to_have_count(0)
    finally:
        orion["status"] = original_status
        page.unroute("**/api/runs/*/events*", handler)
        for route in held:
            route.fulfill(json={"events": [], "truncated": False})
        held.clear()
    page.evaluate("sessionStorage.setItem('dingo.session', 'zephyr')")
    page.reload()
    expect(get(".run-title")).to_have_text("Zephyr")


def check_danger_modal(page):
    get = page.locator
    # The desktop webview has no native dialogs: confirm() returns false at once,
    # so a button that asks with it does nothing.
    assert not re.search(r"\b(?:window\.)?(?:confirm|alert|prompt)\(['\"]", HTML.read_text())
    get('#run-actions button[aria-label="More actions"]').click()
    get("#run-actions .menu-item", has_text="Delete session").click()
    modal = get("#danger-confirm-modal")
    expect(modal).to_be_visible()
    expect(modal).to_contain_text("Zephyr")
    expect(modal).to_contain_text("dingo/zephyr")
    expect(modal).to_contain_text("Queued messages")
    expect(modal).to_contain_text("This action cannot be undone")
    page.keyboard.press("Escape")
    expect(modal).to_be_hidden()
    # Cancel keeps the session in the sidebar.
    expect(get('[data-run-id="zephyr"]')).to_be_visible()


def check_sent_message(page):
    """A message to an idle session is in the chat at once and never looks queued."""
    get = page.locator
    recorded = [dict(seq=0, role="alpha", created_at_ms=NOW, event=dict(type="text_delta", text="Ready."))]
    held = []
    page.route("**/api/runs/vega/events*", lambda route: route.fulfill(json=dict(events=recorded, truncated=False)))
    page.route("**/api/runs/vega/follow", lambda route: held.append(route))
    # The tabs were hidden on the start screen; the highlight still takes the size of its tab.
    page.click("#new-session-btn")
    expect(get("#session-tabs")).to_be_hidden()
    page.click('[data-run-id="vega"]')
    page.wait_for_function("document.querySelector('#session-tabs .ink').offsetWidth === document.getElementById('tab-chat').offsetWidth")
    expect(get("#timeline")).to_contain_text("Ready.")
    bubble = get("#timeline .msg-user", has_text="Start the next step")
    for accepted in (False, True):
        expect(bubble).to_have_count(0)
        page.fill("#main-input", "Start the next step")
        page.press("#main-input", "Enter")
        expect(bubble).to_have_count(1)
        expect(bubble.locator(".msg-wait")).to_have_count(0)
        route = held.pop()
        if accepted:
            recorded.append(dict(seq=1, role="user", created_at_ms=NOW, event=dict(type="text_delta", text="Start the next step")))
            route.fulfill(json=dict(ok=True))
            page.wait_for_timeout(900)
            expect(bubble).to_have_count(1)
            expect(bubble.locator(".msg-wait")).to_have_count(0)
        else:
            # What did not arrive says so in its place, where it can be sent again.
            route.fulfill(status=500, json=dict(error="no answer"))
            expect(bubble).to_contain_text("Not confirmed")
            expect(bubble.get_by_role("button", name="Try again")).to_be_visible()
            bubble.get_by_role("button", name="Remove").click()
    page.unroute("**/api/runs/vega/events*")
    page.unroute("**/api/runs/vega/follow")
    vega = next(r for r in runs if r["id"] == "vega")
    vega["status"] = "completed"
    page.click('[data-run-id="zephyr"]')


def check_delete_session(page):
    get = page.locator
    row = get('[data-run-id="zephyr"]')
    modal = get("#danger-confirm-modal")
    row.click()
    # The session leaves at once, before the server answers and while it still lists it. When
    # the server refuses, it comes back and says why.
    waiting = []
    page.route("**/api/runs/zephyr/delete", lambda route: waiting.append(route))
    get('#run-actions button[aria-label="More actions"]').click()
    get("#run-actions .menu-item", has_text="Delete session").click()
    modal.get_by_role("button", name="Confirm Delete").click()
    expect(modal).to_be_hidden()
    expect(row).to_have_count(0)
    refresh(page)
    expect(row).to_have_count(0)
    assert len(waiting) == 1
    waiting[0].fulfill(status=500, json={"error": "the session is still active"})
    expect(row).to_be_visible()
    expect(get("body")).to_contain_text("was not deleted: the session is still active")

    # Work that exists only in the session is named before it is deleted too.
    row.click()
    get('#run-actions button[aria-label="More actions"]').click()
    get("#run-actions .menu-item", has_text="Delete session").click()
    modal.get_by_role("button", name="Confirm Delete").click()
    expect(row).to_have_count(0)
    assert waiting[1].request.post_data_json == {"force": False}
    folder = "/Users/pat/.local/share/dingo/worktrees/4c28b7ee"
    waiting[1].fulfill(
        status=409,
        json={"error": "pass --force", "unsaved": {"files": ["site/"], "commits": 2}, "folder": folder},
    )
    expect(row).to_be_visible()
    for text in ("site/", "Unmerged commits", folder):
        expect(modal).to_contain_text(text)
    expect(get("body")).not_to_contain_text("--force")
    modal.get_by_role("button", name="Delete session and work").click()
    expect(row).to_have_count(0)
    assert waiting[2].request.post_data_json == {"force": True}
    waiting[2].fulfill(status=500, json={"error": "the disk is full"})
    expect(row).to_be_visible()
    page.unroute("**/api/runs/zephyr/delete")
    row.click()


def check_error_states(page):
    get = page.locator
    # Memory: a 500 must render an explicit error card, not "no memories".
    page.click("#tab-memory")
    fail_memory["on"] = True
    page.click("#tab-memory")
    err_card = get("#memory-error-card")
    expect(err_card).to_contain_text("Could not load the notes")
    expect(err_card).to_contain_text("memory database unavailable")
    fail_memory["on"] = False
    page.click("#memory-retry-btn")
    expect(get("#memory-error-card")).to_have_count(0)
    expect(get("#memory-list")).not_to_contain_text("Could not load the notes")
    # Maintenance: same contract on the Checks tab.
    fail_maintenance["on"] = True
    to_chat(page)
    page.click("#tab-checks")
    maint = get("#maintenance-card")
    expect(maint).to_contain_text("Failed to load maintenance checks")
    expect(maint).to_contain_text("maintenance registry unavailable")
    fail_maintenance["on"] = False
    page.click("#maint-retry-btn")
    expect(maint).to_contain_text("Cargo tests")
    # Chromium logs the two intentional HTTP 500s; the UI handled them.
    errors[:] = [e for e in errors if "500 (Internal Server Error)" not in e]


def check_large_tool_output(page):
    big = "x" * 25_000
    seq = len(events) + 1
    events.append(dict(seq=seq, role="alpha",
                       event=dict(type="tool_call", name="bash",
                                  input=dict(command="cat huge.log")),
                       created_at_ms=NOW))
    events.append(dict(seq=seq + 1, role="alpha",
                       event=dict(type="tool_result", name="bash", output=big, is_error=False),
                       created_at_ms=NOW))
    page.reload()
    step = page.locator('#timeline .step[data-tool="bash"]').last
    expect(step).to_contain_text("cat huge.log")
    step.locator(".row-head").click()
    output = step.locator("pre.io-pre.out")
    expect(output).to_contain_text("[truncated")
    toggle = step.locator(".tool-output-toggle")
    expect(toggle).to_have_text(re.compile("Show full output"))
    toggle.click()
    expect(toggle).to_have_text("Show truncated output")
    assert len(output.inner_text()) == len(big)
    toggle.click()
    expect(toggle).to_have_text(re.compile("Show full output"))


def check_commands_of_the_agent(page):
    get = page.locator
    posts.clear()
    inp = get("#main-input")
    inp.fill("/fru")
    expect(get("#slash-popup")).to_contain_text(re.compile("(Claude|Codex|OpenCode): Says a fruit"))
    inp.press("Tab")
    expect(inp).to_have_value("/Fruit ")
    inp.fill("/compact")
    expect(get("#slash-popup .slash-item")).to_have_count(1)
    inp.fill("/unknown now")
    inp.press("Enter")
    expect(inp).to_have_value("/unknown now")
    assert not any(p.endswith("/api/runs") for p, _ in posts), posts
    inp.fill("/Fruit apple")
    with page.expect_response(lambda r: r.url.endswith("/api/runs") and r.request.method == "POST"):
        inp.press("Enter")
    assert last_post("/api/runs")[1]["prompt"] == "/Fruit apple"


def check_learn_command(page):
    get = page.locator
    posts.clear()
    inp = get("#main-input")
    inp.fill("/learn")
    expect(get("#slash-popup")).to_be_visible()
    expect(get("#slash-popup")).to_contain_text("/learn explore")
    with page.expect_response(lambda r: r.url.endswith("/api/runs") and r.request.method == "POST"):
        inp.press("Enter")
    expect(inp).to_have_value("")
    _path, normal = last_post("/api/runs")
    assert "Extract a reusable skill" in normal["prompt"]
    assert "`learn_skill`" in normal["prompt"]
    assert "overwrite=false" in normal["prompt"]

    posts.clear()
    inp.fill("/learn explore")
    expect(get("#slash-popup")).to_be_visible()
    with page.expect_response(
        lambda r: r.url.endswith("/api/skills/explore") and r.request.method == "POST"
    ):
        inp.press("Enter")
    expect(inp).to_have_value("")
    assert last_post("/api/skills/explore")[1] == {"project_root": "/work/dingo"}
    assert not any(p.endswith("/api/runs") for p, _ in posts), posts
    card = get("#skill-candidate-card")
    expect(card).to_be_visible()
    expect(card).to_contain_text("Suggested skill")
    expect(card).to_contain_text("Reconnect queue idempotency")

    inp.fill("/learn explore auth flow")
    inp.press("Enter")
    expect(inp).to_have_value("")
    page.wait_for_timeout(50)
    _path, focused = last_post("/api/runs")
    assert "auth flow" in focused["prompt"]
    assert "Do not call `learn_skill`" in focused["prompt"]

    page.keyboard.press("Control+k")
    expect(get("#cmd-palette-input")).to_be_visible()
    page.fill("#cmd-palette-input", "> Learn")
    expect(get("#cmd-palette-list")).to_contain_text("Learn skill")
    expect(get("#cmd-palette-list")).to_contain_text("Learn skill (explore)")
    page.fill("#cmd-palette-input", "> Learn skill (explore)")
    page.press("#cmd-palette-input", "Enter")
    page.wait_for_timeout(50)
    _path, palette = last_post("/api/runs")
    assert "Explore the current session" in palette["prompt"]
    assert "Do not call `learn_skill`" in palette["prompt"]
    expect(inp).to_have_value("")
    posts.clear()


def check_reload_command(page):
    get = page.locator
    posts.clear()
    inp = get("#main-input")
    inp.fill("/reload")
    expect(get("#slash-popup")).to_be_visible()
    expect(get("#slash-popup")).to_contain_text("/reload")
    expect(get("#slash-popup")).to_contain_text(
        "Reload project config, roles, skills, and MCP servers"
    )
    seen = []
    def record(req):
        seen.append(req.url)
    page.on("request", record)
    with page.expect_response(
        lambda r: r.url.endswith("/api/config") and r.request.method == "GET"
    ):
        inp.press("Enter")
    expect(inp).to_have_value("")
    expect(get("#toast-host")).to_contain_text("Reloaded")
    expect(get("#timeline")).to_contain_text(
        "Project config, roles, skills, and MCP servers refreshed."
    )
    expect(get("#timeline")).not_to_contain_text("Unknown Command")
    page.remove_listener("request", record)
    assert any(url.split("?")[0].endswith("/api/mcp") for url in seen), seen
    assert any(url.endswith("/api/status") for url in seen), seen
    assert any(url.split("?")[0].endswith("/api/runs") for url in seen), seen
    assert posts == [], posts

    inp.fill("/reload extra")
    inp.press("Enter")
    expect(get("#timeline")).to_contain_text("Usage")
    expect(get("#timeline")).not_to_contain_text("Unknown Command")
    expect(inp).to_have_value("/reload extra")
    assert posts == [], posts
    inp.fill("")
    posts.clear()
def check_skill_candidate_card(page):
    get = page.locator
    # Bare `/learn explore` from check_learn_command opened the card via the explore pipeline.
    to_chat(page)
    card = get("#skill-candidate-card")
    expect(card).to_be_visible()
    expect(card).to_contain_text("Suggested skill")
    expect(card).to_contain_text("Reconnect queue idempotency")
    expect(card).to_contain_text("Keep queued messages idempotent across daemon restarts.")
    expect(card).to_contain_text("85")

    # Visible and contained in the smallest window too.
    page.set_viewport_size(SMALLEST_WINDOW)
    expect(card).to_be_visible()
    box = card.bounding_box()
    assert box and box["x"] >= 0 and box["x"] + box["width"] <= 900.5, box
    assert box["y"] + box["height"] <= 600.5, box
    page.set_viewport_size({"width": 1440, "height": 900})

    # "Review" opens a focus-trapped modal with the full draft and both actions.
    get("#skill-candidate-open-btn").click()
    modal = get("#skill-candidate-modal")
    expect(modal).to_be_visible()
    expect(get("#modal-title")).to_contain_text("Suggested skill")
    expect(get("#skill-candidate-modal-body")).to_contain_text("name: reconnect-queue")
    expect(get("#skill-candidate-modal-body")).to_contain_text("run `zephyr`")
    expect(get("#skill-candidate-approve-btn")).to_be_visible()
    expect(get("#skill-candidate-reject-btn")).to_be_visible()
    page.keyboard.press("Escape")
    expect(get("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))

    get("#skill-candidate-open-btn").click()
    expect(modal).to_be_visible()
    page.mouse.click(5, 5)
    expect(get("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))

    # Approve writes the skill and removes the card.
    get("#skill-candidate-open-btn").click()
    expect(modal).to_be_visible()
    with page.expect_response(
        lambda r: r.url.endswith("/api/skills/candidates/approve") and r.request.method == "POST"
    ):
        page.click("#skill-candidate-approve-btn")
    assert last_post("/api/skills/candidates/approve")[1] == {
        "id": "cand-1", "project_root": "/work/dingo",
    }
    expect(card).to_be_hidden()
    assert skill_candidates_state["approved"][-1]["path"] == (
        "/work/dingo/.dingo/skills/reconnect-queue/SKILL.md"
    )

    # "Scan sessions" on the Skills page starts the background scan; the card appears automatically.
    page.click("#tab-skills")
    expect(get("#skills-scan-btn")).to_be_visible()
    with page.expect_response(
        lambda r: r.url.endswith("/api/skills/explore") and r.request.method == "POST"
    ):
        page.click("#skills-scan-btn")
    assert last_post("/api/skills/explore")[1] == {"project_root": "/work/dingo"}
    # The result shows where the scan was started, not only in the chat.
    expect(card).to_be_visible()
    expect(card).to_contain_text("Diff review flow")
    get("#skill-candidate-open-btn").click()
    expect(modal).to_be_visible()
    expect(get("#skill-candidate-modal-body")).to_contain_text("name: diff-review-flow")
    with page.expect_response(
        lambda r: r.url.endswith("/api/skills/candidates/reject") and r.request.method == "POST"
    ):
        page.click("#skill-candidate-reject-btn")
    assert last_post("/api/skills/candidates/reject")[1] == {
        "id": "cand-2", "project_root": "/work/dingo",
    }
    expect(card).to_be_hidden()
    assert len(skill_candidates_state["approved"]) == 1
    assert skill_candidates_state["rejected"] == ["cand-2"]

    page.click("#new-session-btn")
    expect(get("#pane-chat")).to_be_visible()
    # With the slash popup dismissed, Enter still reaches sendMainMessage's /learn dispatch.
    posts.clear()
    inp = get("#main-input")
    inp.fill("/learn explore")
    expect(get("#slash-popup")).to_be_visible()
    page.keyboard.press("Escape")
    expect(get("#slash-popup")).to_be_hidden()
    with page.expect_response(
        lambda r: r.url.endswith("/api/skills/explore") and r.request.method == "POST"
    ):
        inp.press("Enter")
    expect(inp).to_have_value("")
    assert last_post("/api/skills/explore")[1] == {"project_root": "/work/dingo"}
    assert not any(p.endswith("/api/runs") for p, _ in posts), posts
    expect(card).to_be_visible()
    expect(card).to_contain_text("Release notes draft")


def check_prompt_history(page):
    get = page.locator
    page.evaluate("localStorage.removeItem('dingo_prompt_history')")
    page.reload()
    expect(get("#welcome-view")).to_be_visible()
    inp = get("#main-input")

    def start(route):
        if route.request.method != "POST":
            return route.fallback()
        runs.append(session("Fresh", "first recalled prompt"))
        route.fulfill(json=dict(ok=True, run_id="fresh"))

    page.route(re.compile(r"/api/runs$"), start)
    inp.fill("first recalled prompt")
    inp.press("Enter")
    expect(inp).to_have_value("")
    # It is on the disk as soon as Dingo has named the session and says that it is not private.
    page.wait_for_function("""() => localStorage.getItem('dingo_prompt_history') === '["first recalled prompt"]'""")
    inp.fill("unsent draft")
    inp.press("ArrowUp")
    expect(inp).to_have_value("first recalled prompt")
    inp.press("ArrowDown")
    expect(inp).to_have_value("unsent draft")
    page.unroute(re.compile(r"/api/runs$"))
    runs.clear()
    page.reload()
    expect(get("#welcome-view")).to_be_visible()


def check_modal_dirty_guard(page):
    get = page.locator
    page.click("#tab-memory")
    opener = get("#memory-add-open-btn")
    press(opener)
    expect(get("#modal-box textarea")).to_be_visible()
    page.fill("#modal-box textarea", "unsaved change")
    get("#modal-backdrop").click(position={"x": 5, "y": 5})
    expect(get("#modal-box")).to_be_visible()
    expect(get("#modal-unsaved-notice")).to_be_visible()
    expect(get("#modal-unsaved-notice")).to_contain_text("Unsaved changes")
    get('#modal-box button[aria-label="Close dialog"]').click()
    expect(get("#modal-box")).to_be_hidden()
    expect(opener).to_be_focused()
    # A clean modal still closes directly on backdrop click.
    opener.click()
    expect(get("#modal-box textarea")).to_be_visible()
    get("#modal-backdrop").click(position={"x": 5, "y": 5})
    expect(get("#modal-box")).to_be_hidden()
    # Esc still discards a dirty modal.
    opener.click()
    page.fill("#modal-box textarea", "escape discard")
    page.keyboard.press("Escape")
    expect(get("#modal-box")).to_be_hidden()
    page.click("#new-session-btn")


def check_merge_queue_scroll(page):
    get = page.locator
    page.set_viewport_size(SMALLEST_WINDOW)
    open_settings(page)
    expect(get("#settings-page")).to_be_visible()
    page.click("#merge-queue-btn")
    expect(get("#settings-pane-merge")).to_be_visible()
    expect(get("#modal-box")).to_be_hidden()
    expect(get("#settings-pane-merge .mq-row")).to_have_count(len(merge_candidates))
    expect(get("#settings-pane-merge .mq-group")).to_have_count(2)
    checks = get("#settings-pane-merge .mq-verify")
    expect(checks.nth(0)).to_have_text("verify: cargo test -p dingo-cli · not run yet")
    expect(checks.nth(1)).to_have_text(
        "verify: will not run, so this branch will not merge · the user has not approved the [verify] commands"
    )
    expect(get("#settings-pane-merge .modal-head")).to_be_visible()
    expect(get("#settings-pane-merge .modal-foot")).to_be_visible()
    layout = page.evaluate("""() => {
      const pageEl = document.getElementById('settings-page');
      const pane = document.getElementById('settings-pane-merge');
      const shell = pane.querySelector('.settings-merge-shell');
      const body = pane.querySelector('.mq-body');
      const list = pane.querySelector('.mq-list');
      const head = pane.querySelector('.modal-head');
      const foot = pane.querySelector('.modal-foot');
      return {
        viewportHeight: window.innerHeight,
        boxHeight: pageEl.getBoundingClientRect().height,
        paneOverflowY: getComputedStyle(pane).overflowY,
        shellOverflowY: getComputedStyle(shell).overflowY,
        bodyOverflowY: getComputedStyle(body).overflowY,
        listOverflowY: getComputedStyle(list).overflowY,
        bodyClientHeight: body.clientHeight,
        bodyScrollHeight: body.scrollHeight,
        headTop: head.getBoundingClientRect().top,
        footBottom: foot.getBoundingClientRect().bottom,
        boxScrollWidth: pageEl.scrollWidth,
        boxClientWidth: pageEl.clientWidth,
      };
    }""")
    assert layout["boxHeight"] <= layout["viewportHeight"] + 1, layout
    assert layout["shellOverflowY"] == "hidden", layout
    assert layout["paneOverflowY"] == "hidden", layout
    assert layout["bodyOverflowY"] in ("auto", "scroll"), layout
    assert layout["listOverflowY"] == "visible", layout
    assert layout["bodyScrollHeight"] > layout["bodyClientHeight"], layout
    assert layout["boxScrollWidth"] <= layout["boxClientWidth"] + 1, layout

    page.mouse.move(195, 280)
    for _ in range(12):
        page.mouse.wheel(0, 400)
    get("#settings-pane-merge .mq-row").last.scroll_into_view_if_needed()
    scrolled = page.evaluate("""() => {
      const pane = document.getElementById('settings-pane-merge');
      const body = pane.querySelector('.mq-body');
      const head = pane.querySelector('.modal-head');
      const foot = pane.querySelector('.modal-foot');
      const rows = pane.querySelectorAll('.mq-row');
      const last = rows[rows.length - 1];
      const bodyRect = body.getBoundingClientRect();
      const lastRect = last.getBoundingClientRect();
      return {
        bodyScrollTop: body.scrollTop,
        lastTop: lastRect.top,
        lastBottom: lastRect.bottom,
        bodyTop: bodyRect.top,
        bodyBottom: bodyRect.bottom,
        headTop: head.getBoundingClientRect().top,
        footBottom: foot.getBoundingClientRect().bottom,
      };
    }""")
    assert scrolled["bodyScrollTop"] > 0, scrolled
    assert scrolled["lastTop"] >= scrolled["bodyTop"] - 1, scrolled
    assert scrolled["lastBottom"] <= scrolled["bodyBottom"] + 1, scrolled
    assert abs(scrolled["headTop"] - layout["headTop"]) <= 1, (layout, scrolled)
    assert abs(scrolled["footBottom"] - layout["footBottom"]) <= 1, (layout, scrolled)

    wrap_styles = page.evaluate("""() => Array.from(
      document.querySelectorAll('#settings-pane-merge .mq-branch, #settings-pane-merge .mq-group-path')
    ).map(el => ({
      whiteSpace: getComputedStyle(el).whiteSpace,
      overflowWrap: getComputedStyle(el).overflowWrap,
    }))""")
    assert wrap_styles, "expected branch and project path text"
    assert all(
        s["whiteSpace"] != "nowrap" and s["overflowWrap"] in ("anywhere", "break-word")
        for s in wrap_styles
    ), wrap_styles
    clipped = page.evaluate("""() => {
      const pane = document.getElementById('settings-pane-merge');
      const bodyRect = pane.querySelector('.mq-body').getBoundingClientRect();
      const bad = [];
      pane.querySelectorAll('.mq-group-head strong, .mq-group-path, .mq-run-name, .mq-branch').forEach((el) => {
        const rect = el.getBoundingClientRect();
        if (el.scrollWidth > el.clientWidth + 1 || rect.right > bodyRect.right + 1) {
          bad.push({ cls: el.className, text: el.textContent.slice(0, 60),
                     scrollWidth: el.scrollWidth, clientWidth: el.clientWidth,
                     right: rect.right, bodyRight: bodyRect.right });
        }
      });
      return bad;
    }""")
    assert clipped == [], clipped
    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()
    page.set_viewport_size({"width": 1440, "height": 900})


def check_agent_faces(page):
    """The face says what the run is doing; the words next to it say the same."""
    get = page.locator
    row = get('.run-row[data-run-id="zephyr"]')
    face = row.locator(".dg-av")
    lead = get("#timeline .turn .dg-av").last
    expect(face.locator("svg .dg-tile")).to_have_count(1)
    for status, mood, label in [
        ("failed", "fail", "Failed"),
        ("ready_for_merge", "idle", "Ready to merge"),
        ("running", None, None),
    ]:
        runs[1]["status"] = status
        refresh(page)
        if label:
            expect(row.locator(".run-state")).to_have_text(label)
            expect(face).to_have_attribute("data-mood", mood)
            expect(lead).to_have_attribute("data-mood", mood)
    # The last event is text, so the open session is writing.
    expect(row.locator(".run-state")).to_have_text("Writing")
    expect(face).to_have_attribute("data-mood", "type")
    expect(lead).to_have_attribute("data-mood", "type")

    # Faces move while motion is welcome and hold still when it is not.
    moving = """async el => {
        const parts = () => [...el.querySelectorAll('[transform]')].map(n => n.getAttribute('transform')).join();
        const before = parts();
        await new Promise(r => setTimeout(r, 700));
        return parts() !== before;
    }"""
    assert lead.evaluate(moving)
    page.emulate_media(reduced_motion="reduce")
    page.wait_for_timeout(100)
    assert not lead.evaluate(moving)
    page.emulate_media(reduced_motion="no-preference")


def check_face_editor(page):
    """Every part can be picked by hand, and a face never wears more than two accessories."""
    part = lambda key: page.locator(f'.bot-look select[data-part="{key}"]')
    more = page.locator(".bot-look-more")
    expect(part("head")).to_be_hidden()
    more.locator("summary").click()
    for key in ["head", "coat", "earL", "earR", "hat", "eyewear", "neck", "ear"]:
        expect(part(key)).to_be_visible()
    for gone in ["Pencil", "Sprout", "Leaf"]:
        expect(page.locator(".bot-look option", has_text=gone)).to_have_count(0)
    for key in ["hat", "eyewear", "neck", "ear"]:
        part(key).select_option("")
    part("head").select_option("round")
    part("earL").select_option("flop")
    part("hat").select_option("beanie")
    part("eyewear").select_option("round")
    part("neck").select_option("scarf")
    expect(part("hat")).to_have_value("")
    expect(part("eyewear")).to_have_value("round")
    expect(part("neck")).to_have_value("scarf")


def check_bots_and_simple_mode(page):
    get = page.locator
    # Projects | Bots switch inside Advanced sidebar
    page.click("#sb-mode-bots")
    expect(get("#bot-list-wrap")).to_be_visible()
    expect(get("#bot-list .bot-row")).to_have_count(4)
    expect(get("#bot-list")).to_contain_text("Alpha")
    expect(get("#bot-list")).to_contain_text("Hunter")
    expect(get("#bot-list")).to_contain_text("Scout")
    expect(get("#bot-list")).to_contain_text("Watchdog")
    assert page.url == "http://localhost/"
    # The fixtures hold the colours from before Alpha and Watchdog traded faces.
    for bot, color in {"alpha": "#2eb8a6", "watchdog": "#f2b43c", "hunter": "#4a9eff"}.items():
        face = get(f"#bot-list .bot-row[data-bot-id='{bot}'] .dg-av").first
        assert face.evaluate("n => n.style.getPropertyValue('--agent')") == color, bot
    # Simulate Alpha saving a profile while the user stays in the same chat.
    get("#bot-list .bot-row[data-bot-id='alpha']").click()
    expect(get("#bot-chat-empty")).to_contain_text("Alpha")
    designer = dict(bots_state[1], id=99, bot_id="designer", author="alpha",
                    profile=dict(bots_state[1]["profile"], name="Designer"))
    bots_state.append(designer)
    try:
        row = get("#bot-list .bot-row[data-bot-id='designer']")
        expect(row).to_contain_text("Designer", timeout=6500)
        expect(get("#bot-chat-empty")).to_contain_text("Alpha")
    finally:
        bots_state.remove(designer)
    expect(row).to_have_count(0, timeout=6500)
    hunter = get("#bot-list .bot-row[data-bot-id='hunter']")
    hunter.hover()
    hunter.locator(".bot-row-edit").click()
    check_face_editor(page)
    with page.expect_request(lambda r: r.method == "POST" and r.url.endswith("/api/bots")) as write:
        page.get_by_role("button", name="Save", exact=True).click()
    assert write.value.headers["x-dingo-editor"] == ACCESS_KEY
    saved = write.value.post_data_json["profile"]["avatar"]
    assert saved.startswith("face:round.flop.") and saved.count(".") == 8, saved
    # A new bot starts with a random look and gets another one on every press.
    page.click("#new-bot-btn")
    looks = set()
    for _ in range(4):
        looks.add(get(".bot-modal-preview .dg-av svg").evaluate("n => n.outerHTML.replace(/dg-c-\\d+/g, '')"))
        page.get_by_role("button", name="New random look").click()
    assert len(looks) > 1, "the refresh button must change the face"
    page.get_by_role("button", name="Cancel", exact=True).click()
    # Selecting a bot opens its dedicated direct bot chat (separate from project sessions)
    get("#bot-list .bot-row[data-bot-id='hunter']").click()
    expect(get("#bot-chat-empty")).to_be_visible()
    expect(get("#bot-chat-empty")).to_contain_text("Hunter")
    # Toggle Simple Mode from Settings -> General and back to Advanced
    open_settings(page)
    expect(get("#ui-mode-simple-btn")).to_be_visible()
    page.click("#ui-mode-simple-btn")
    expect(get("body")).to_have_attribute("data-ui-mode", "simple")
    page.click("#ui-mode-advanced-btn")
    expect(get("body")).to_have_attribute("data-ui-mode", "advanced")
    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()
    # Return to Projects view and Zephyr run for remaining checks
    page.click("#sb-mode-projects")
    expect(get("#run-list")).to_be_visible()
    get("#run-list .run-row[data-run-id='zephyr']").click()
    expect(get(".run-title")).to_have_text("Zephyr")


PNG_BYTES = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
    "0000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082"
)


def check_image_memory(browser):
    """Images can be 10 MiB each, so a long chat must not keep them all."""
    page = browser.new_page(viewport={"width": 1280, "height": 860})
    page.set_default_timeout(5000)
    count = 40
    name = "shot{}.png".format
    chat = [dict(seq=1, role="user", created_at_ms=NOW, event=dict(type="text_delta", user=True, text=" ".join(
        f"[image: /Users/me/.local/share/dingo/attachments/zephyr/{name(i)}]" for i in range(count))))]
    loads = {}
    def intercept(route):
        path = route.request.url.split("?")[0]
        if path.endswith("/zephyr/events"):
            return route.fulfill(json=dict(events=chat, truncated=False))
        if "/api/attachments/" in path:
            shot = path.rsplit("/", 1)[1]
            loads[shot] = loads.get(shot, 0) + 1
        return respond(route)
    page.route("**/*", intercept)
    page.goto(PRIVATE_LINK)
    page.click('[data-run-id="zephyr"]')
    thumbs = page.locator("#timeline .img-chip-thumb")
    expect(thumbs).to_have_count(count)
    page.wait_for_function("""() => [...document.querySelectorAll('#timeline .img-chip-thumb')]
        .every(img => img.complete && img.naturalWidth)""")
    released = thumbs.evaluate_all("""imgs => Promise.all(imgs.map(
        img => fetch(img.src).then(() => false, () => true)))""")
    assert all(released), f"{released.count(False)} of {count} blob URLs are still alive"

    def loads_after_preview(index):
        thumbs.nth(index).click()
        full = page.locator("#modal-box .img-preview-full")
        expect(full).to_have_js_property("naturalWidth", 1)
        page.keyboard.press("Escape")
        expect(page.locator("#modal-box")).to_be_hidden()
        return loads[name(index)]
    newest = loads[name(count - 1)]
    assert loads_after_preview(count - 1) == newest, "a recent image is loaded once"
    oldest = loads[name(0)]
    assert loads_after_preview(0) == oldest + 1, "an old image is still cached"
    page.close()


def check_image_attachments(page):
    get = page.locator
    inp = get("#main-input")
    bar = get("#composer-attachments")
    inp.fill("Check  here")
    inp.evaluate("(el) => el.setSelectionRange(6, 6)")
    page.set_input_files("#image-file", files=[dict(name="one.png", mimeType="image/png", buffer=PNG_BYTES)])
    expect(bar).to_be_visible()
    expect(bar.locator(".composer-att-item")).to_have_count(1)
    expect(bar.locator("img")).to_have_attribute("src", re.compile("^blob:"))
    expect(bar).to_contain_text("Image 1")
    expect(inp).to_have_value(re.compile(r"^Check \[image 1\] +here$"))

    # Draft/session split: switching sessions hides Zephyr's attachment and marker.
    page.click('[data-run-id="vega"]')
    expect(bar).to_be_hidden()
    expect(inp).to_have_value("")
    page.click('[data-run-id="zephyr"]')
    expect(bar).to_be_visible()
    expect(inp).to_have_value(re.compile(r"^Check \[image 1\] +here$"))

    inp.focus()
    inp.evaluate("(el) => el.setSelectionRange(el.value.length, el.value.length)")
    page.set_input_files("#image-file", files=[dict(name="two.png", mimeType="image/png", buffer=PNG_BYTES)])
    expect(bar.locator(".composer-att-item")).to_have_count(2)
    expect(bar).to_contain_text("Image 2")
    expect(inp).to_have_value(re.compile(r"\[image 1\].*\[image 2\]"))

    # Removing the first image renumbers the remaining inline reference.
    bar.locator(".composer-att-remove").first.click()
    expect(bar.locator(".composer-att-item")).to_have_count(1)
    expect(bar).to_contain_text("Image 1")
    value = inp.input_value()
    assert "[image 1]" in value and "[image 2]" not in value, value

    # Re-upload fills [image 2]; sending resolves both markers to backend paths.
    inp.focus()
    inp.evaluate("(el) => el.setSelectionRange(el.value.length, el.value.length)")
    page.set_input_files("#image-file", files=[dict(name="three.png", mimeType="image/png", buffer=PNG_BYTES)])
    expect(bar.locator(".composer-att-item")).to_have_count(2)
    expect(inp).to_have_value(re.compile(r"\[image 1\].*\[image 2\]"))

    runs[1]["status"] = "completed"
    with page.expect_response(lambda r: r.request.method == "GET" and r.url.split("?")[0].endswith("/api/runs")):
        refresh(page)
    expect(get("#main-send-btn")).to_have_attribute("data-mode", "send")
    with page.expect_response(lambda r: r.request.method == "POST" and "/follow" in r.url):
        page.click("#main-send-btn")
    expect(bar).to_be_hidden()
    expect(inp).to_have_value("")
    path, payload = last_post("/follow")
    assert path.endswith("/zephyr/follow")
    prompt = payload["prompt"]
    base = "/Users/me/.local/share/dingo/attachments/zephyr/"
    assert f"[image: {base}upload2.png]" in prompt, prompt
    assert f"[image: {base}upload3.png]" in prompt, prompt
    assert "[image 1]" not in prompt and "[image 2]" not in prompt, prompt
    assert "Check" in prompt
    posts.pop()


def check_settings_and_mcp(page):
    get = page.locator
    open_settings(page)
    expect(get("#settings-page")).to_be_visible()
    expect(get("#settings-nav-general")).to_have_attribute("aria-selected", "true")
    expect(get("#settings-nav-general")).to_have_attribute("aria-current", "page")
    expect(get("#settings-nav-general")).to_be_visible()
    expect(get("#settings-backdrop .settings-nav-btn")).to_have_count(11)
    get("#settings-nav-voice").click()
    expect(get("#settings-pane-voice")).to_be_visible()
    get("#settings-nav-voice").click()
    expect(get("#settings-voice-host")).to_contain_text("Identify different speakers")
    expect(get("#voice-words-manage-btn")).to_be_visible()
    expect(get("#voice-add-lang-btn")).to_be_visible()
    get("#voice-add-lang-btn").click()
    expect(get("#voice-pack-search")).to_be_visible()
    get("#voice-pack-search").fill("German")
    expect(get("#settings-voice-host")).to_contain_text("French · German")
    get("#voice-pack-search").fill("")
    get("#voice-add-lang-btn").click()

    # The command line version has no speech engine: no language to download for nothing.
    speech_engine = [False]

    def without_meetings(route):
        route.fulfill(json={"dictation_available": speech_engine[0], "meetings_supported": False, "packs": [
            {"id": "tinyasr-en", "name": "English", "category": "stt", "description": "English.", "languages": ["en"],
             "size": "32 MB", "status": "not_installed", "error": None},
            {"id": "supertonic-3", "name": "Read replies aloud", "category": "feature", "description": "Listen.",
             "languages": ["en"], "size": "385 MB", "status": "not_installed", "error": None},
        ]})

    page.route("**/api/voice-packs", without_meetings)
    get("#settings-voice-host").get_by_role("button", name="Refresh").click()
    expect(get("#settings-voice-host")).to_contain_text("Dictation needs the Dingo desktop app.")
    expect(get("#settings-voice-host")).to_contain_text("Read replies aloud")
    expect(get("#settings-voice-host")).not_to_contain_text("meeting")
    expect(get("#voice-add-lang-btn")).to_have_count(0)
    expect(get("#voice-install-detected")).to_have_count(0)
    # The app on Linux has one, but no meetings.
    speech_engine[0] = True
    get("#settings-voice-host").get_by_role("button", name="Refresh").click()
    expect(get("#voice-add-lang-btn")).to_be_visible()
    expect(get("#settings-voice-host")).not_to_contain_text("desktop app")
    expect(get("#settings-voice-host")).not_to_contain_text("meeting")
    page.unroute("**/api/voice-packs", without_meetings)
    get("#settings-voice-host").get_by_role("button", name="Refresh").click()
    expect(get("#voice-add-lang-btn")).to_be_visible()

    get("#settings-nav-general").click()
    expect(get("#settings-pane-general")).to_be_visible()
    expect(get("#perm-mode-select")).to_be_visible()
    # Each program has its own modes, and says what the chosen one lets it do.
    claude = get("#provider-modes .settings-row").first
    expect(claude).to_contain_text("Claude checks each step itself.")
    get("#provider-mode-claude").select_option("full")
    expect(claude).to_contain_text("Never asks.")
    assert last_post("/api/settings")[1] == dict(provider_mode=dict(provider="claude", mode="full"))
    expect(get("#accent-select")).to_be_visible()
    # Model, provider and effort have one home.
    expect(get("#settings-pane-general")).not_to_contain_text("Effort")
    get("#settings-nav-pack").click()
    table = get("#settings-pack-host .pack-table")
    expect(table.locator("[data-pack-role]")).to_have_count(4)
    table.locator('[data-pack-role="scout"] [data-cell="effort"]').click()
    page.click('.pop [data-effort="high"]')
    expect(table.locator('[data-pack-role="scout"] [data-cell="effort"]')).to_contain_text("High")
    saved = last_post("/api/settings")[1]
    assert saved["effort"] == "high" and saved["effort_role"] == "scout" and "run_id" not in saved, saved

    # Left menu switches sections and maintains selected/current state.
    get("#settings-nav-maintenance").click()
    expect(get("#settings-pane-maintenance")).to_be_visible()
    expect(get("#settings-nav-maintenance")).to_have_attribute("aria-selected", "true")
    expect(get("#settings-nav-general")).to_have_attribute("aria-selected", "false")
    expect(get("#settings-maintenance-card")).to_contain_text("Cargo tests")

    # MCP panel: list, test, toggle, add, remove, empty, error.
    get("#settings-nav-mcp").click()
    expect(get("#settings-pane-mcp")).to_be_visible()
    expect(get("#mcp-server-list")).to_contain_text("filesystem")
    expect(get("#mcp-server-list")).to_contain_text("stdio")
    expect(get("#mcp-server-list")).to_contain_text("2 tools")

    get('[data-mcp-test="filesystem"]').click()
    expect(get('[data-mcp-test-result="filesystem"]')).to_contain_text("Connection OK · 2 tools")
    expect(get('[data-mcp-test-result="filesystem"]')).to_contain_text("read_file")
    expect(get('[data-mcp-test="filesystem"]')).to_be_enabled()
    assert last_post("/api/mcp/test")[1] == {"project_root": "/work/dingo", "name": "filesystem"}

    fs_card = get('[data-mcp-server="filesystem"]')
    get('[data-mcp-toggle="filesystem"]').click()
    expect(fs_card).to_have_class(re.compile(r"is-disabled"))
    expect(get('[data-mcp-toggle="filesystem"]')).to_have_text("Enable")
    assert last_post("/api/mcp")[1] == {
        "project_root": "/work/dingo", "action": "toggle", "name": "filesystem", "enabled": False,
    }
    get('[data-mcp-toggle="filesystem"]').click()
    expect(fs_card).not_to_have_class(re.compile(r"is-disabled"))
    expect(get('[data-mcp-toggle="filesystem"]')).to_have_text("Disable")
    assert last_post("/api/mcp")[1] == {
        "project_root": "/work/dingo", "action": "toggle", "name": "filesystem", "enabled": True,
    }

    get("#mcp-add-toggle").click()
    expect(get("#mcp-add-form")).to_be_visible()
    get("#mcp-name-input").fill("broken")
    get("#mcp-command-input").fill("npx")
    get("#mcp-args-input").fill("-y broken-pkg")
    get("#mcp-add-submit").click()
    expect(get('[data-mcp-server="broken"]')).to_be_visible()
    add_payload = last_post("/api/mcp")[1]
    assert add_payload["action"] == "add" and add_payload["name"] == "broken"
    assert add_payload["transport"] == "stdio" and add_payload["command"] == "npx"
    assert add_payload["args"] == ["-y", "broken-pkg"] and add_payload["url"] == ""
    assert add_payload["project_root"] == "/work/dingo"

    get('[data-mcp-test="broken"]').click()
    expect(get('[data-mcp-test-result="broken"]')).to_contain_text("Connection failed")
    expect(get('[data-mcp-test-result="broken"]')).to_contain_text("spawn failed")
    expect(get('[data-mcp-test="broken"]')).to_be_enabled()

    get('[data-mcp-remove="broken"]').click()
    expect(get('[data-mcp-remove-confirm="broken"]')).to_be_visible()
    get('[data-mcp-remove-confirm="broken"]').click()
    expect(get('[data-mcp-server="broken"]')).to_have_count(0)
    assert last_post("/api/mcp")[1] == {
        "project_root": "/work/dingo", "action": "remove", "name": "broken",
    }

    # Inline add error keeps the form values for retry.
    mcp_state["fail_add"] = True
    get("#mcp-add-toggle").click()
    get("#mcp-name-input").fill("dup")
    get("#mcp-command-input").fill("npx")
    get("#mcp-add-submit").click()
    expect(get("#mcp-form-error")).to_be_visible()
    expect(get("#mcp-form-error")).to_contain_text("already exists")
    expect(get("#mcp-name-input")).to_have_value("dup")
    mcp_state["fail_add"] = False
    get("#mcp-add-form").get_by_role("button", name="Cancel").click()
    expect(get("#mcp-add-form")).to_have_count(0)

    original_servers = [dict(srv) for srv in mcp_state["servers"]]
    mcp_state["servers"] = []
    get("#settings-nav-general").click()
    get("#settings-nav-mcp").click()
    expect(get("#mcp-empty-state")).to_be_visible()
    expect(get("#mcp-empty-state")).to_contain_text("No MCP servers yet")
    mcp_state["servers"] = original_servers

    mcp_state["fail_get"] = True
    get("#settings-nav-general").click()
    get("#settings-nav-mcp").click()
    expect(get("#mcp-error-card")).to_be_visible()
    expect(get("#mcp-error-card")).to_contain_text("Could not load MCP servers")
    expect(get("#mcp-error-card")).to_contain_text("mcp backend unreachable")
    mcp_state["fail_get"] = False
    get("#mcp-error-card").get_by_role("button", name="Retry").click()
    expect(get("#mcp-server-list")).to_contain_text("filesystem")

    # About & Updates renders current/channel and checks for updates with force=1.
    get("#settings-nav-about").click()
    expect(get("#settings-about-host")).to_contain_text("v0.1.0-dev")
    expect(get("#settings-about-host")).to_contain_text("dev")
    update_state.update(latest="v0.2.0", update_available=True, url="https://example.com/releases")
    get("#about-check-update-btn").click()
    expect(get("#about-update-result")).to_contain_text("Update available: v0.2.0")
    expect(get("#about-update-result")).to_contain_text("v0.1.0-dev")
    assert any("force=1" in url for url in update_calls), update_calls
    update_state.update(latest=None, update_available=False, url=None)

    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()

    # In-app Meetings tab reads saved Markdown transcripts, exposes native folder picker,
    # and hands off to a dedicated Meetings session with the transcript as a quote chip.
    # Without a recorder the page says so. It used to ask for a language that was installed.
    def without_recorder(route):
        route.fulfill(json={"available": False, "blocked_by": "platform", "active": None, "recent_files": [],
                            "installed_languages": [{"code": "tr", "label": "Turkish (tr)"}]})

    page.route("**/api/meetings", without_recorder)
    get("#tab-meetings").click()
    expect(get("#meetings-reader")).to_contain_text("Recording works on macOS and Windows only")
    expect(get("#meetings-reader")).not_to_contain_text("Speech language required")
    expect(get("#meetings-reader").get_by_role("button", name="Open Voice settings")).to_have_count(0)
    for control in ("meeting-toggle-btn", "meeting-title-input", "meeting-lang-select", "meeting-folder-pick", "meeting-folder-reveal"):
        expect(get(f"#{control}")).to_be_hidden()
    page.unroute("**/api/meetings", without_recorder)
    # A Windows computer without a sound device has a language, so the page must not ask for one.
    def without_device(route):
        route.fulfill(json={"available": False, "blocked_by": "device", "active": None, "recent_files": [],
                            "output_dir": "C:\\Users\\Test\\Team notes",
                            "installed_languages": [{"code": "tr", "label": "Turkish (tr)"}]})

    page.route("**/api/meetings", without_device)
    get("#tab-chat").dispatch_event("click")
    get("#tab-meetings").click()
    expect(get("#meetings-reader")).to_contain_text("No microphone or speakers found")
    expect(get("#meetings-reader").get_by_role("button", name="Open Voice settings")).to_have_count(0)
    expect(get("#meeting-folder-label")).to_have_text("Team notes")
    page.unroute("**/api/meetings", without_device)
    get("#tab-chat").dispatch_event("click")

    get("#tab-meetings").click()
    expect(get("#pane-meetings")).to_be_visible()
    expect(get("#meetings-list")).to_contain_text("Weekly Sync")
    expect(get("#meetings-reader")).to_contain_text("Ship the voice catalog.")
    expect(get("#meeting-lang-select option")).to_have_count(2)
    expect(get("#meeting-folder-pick")).to_be_visible()
    on_mac = page.evaluate("/Mac/.test(navigator.platform)")
    expect(get("#meeting-folder-reveal")).to_have_text("Finder" if on_mac else "Explorer")
    get('.meetings-item-del[aria-label="Delete Weekly Sync"]').click()
    expect(get("#danger-confirm-modal")).to_contain_text("meeting-1_sync.md")
    get("#danger-cancel-btn").click()
    expect(get("#meetings-list")).to_contain_text("Weekly Sync")
    assert deleted_meetings == []
    get('.meetings-item-del[aria-label="Delete Weekly Sync"]').click()
    get("#danger-confirm-btn").click()
    expect(get("#modal-backdrop")).to_be_hidden()
    expect(get("#meetings-list")).to_contain_text("No saved meetings yet.")
    assert deleted_meetings == ["meeting-1_sync.md"]
    deleted_meetings.clear()
    page.reload()
    get("#tab-meetings").click()
    expect(get("#meetings-reader")).to_contain_text("Ship the voice catalog.")
    get("#meeting-summarize-btn").click()
    expect(get("#welcome-project-name")).to_have_text("dingo-meetings")
    expect(get("#timeline [data-seq]")).to_have_count(0)
    expect(get("#composer-quotes")).to_be_visible()
    expect(get("#composer-quotes")).to_contain_text("Meeting: Weekly Sync")
    expect(get("#main-input")).to_have_value(re.compile(r"Summarize this meeting"))
    get("#composer-quotes .composer-quote-remove").click()
    get("#main-input").fill("")

    errors[:] = [e for e in errors if "400 (Bad Request)" not in e]


def check_learning_settings(page):
    get = page.locator
    open_settings(page)
    expect(get("#settings-page")).to_be_visible()
    get("#settings-nav-learning").click()
    expect(get("#settings-pane-learning")).to_be_visible()
    expect(get("#settings-nav-learning")).to_have_attribute("aria-selected", "true")
    expect(get("#settings-pane-learning")).to_contain_text("Skill learning")
    expect(get("#learning-provider-select")).to_be_visible()
    expect(get("#learning-provider-select")).to_have_value("codex")
    expect(get("#learning-model-select")).to_be_visible()
    expect(get("#learning-model-select option[value='']")).to_have_text("Use default model")
    expect(get("#learning-model-select")).to_have_value("")
    expect(get("#learning-save-btn")).to_be_visible()

    with page.expect_response(lambda r: r.url.endswith("/api/settings") and r.request.method == "POST"):
        get("#learning-save-btn").click()
    expect(get("#toast-host")).to_contain_text("Learning model updated")
    payload = last_post("/api/settings")[1]
    assert payload == {"role_model": {"role": "learner", "provider": "codex", "model": None}}, payload

    get("#learning-model-select").select_option("gpt-6.3-astra")
    with page.expect_response(lambda r: r.url.endswith("/api/settings") and r.request.method == "POST"):
        get("#learning-save-btn").click()
    expect(get("#toast-host")).to_contain_text("Learning model updated")
    payload = last_post("/api/settings")[1]
    assert payload == {
        "role_model": {"role": "learner", "provider": "codex", "model": "gpt-6.3-astra"}
    }, payload

    get("#learning-provider-select").select_option("")
    expect(get("#learning-model-input")).to_be_visible()
    with page.expect_response(lambda r: r.url.endswith("/api/settings") and r.request.method == "POST"):
        get("#learning-save-btn").click()
    expect(get("#toast-host")).to_contain_text("Learning model updated")
    payload = last_post("/api/settings")[1]
    assert payload["role_model"] == {
        "role": "learner", "provider": "codex", "model": None
    }, payload

    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()


def check_update_banner(page):
    get = page.locator
    update_state.update(latest="v0.2.0", update_available=True, url="https://example.com/releases")
    page.reload()
    banner = get("#update-banner")
    expect(banner).to_be_visible()
    expect(banner).to_contain_text("Update available: v0.2.0 (current v0.1.0-dev)")
    get("#update-banner-open").click()
    expect(get("#settings-pane-about")).to_be_visible()
    expect(get("#settings-page")).to_contain_text("v0.2.0")
    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()
    get("#update-banner-dismiss").click()
    expect(banner).to_be_hidden()
    update_state.update(latest=None, update_available=False, url=None)


def check_onboarding_wizard(page):
    get = page.locator
    onboarding_state.update(complete=False, mode="basic")
    page.reload()
    expect(get("#onboarding-backdrop")).to_be_visible()
    expect(get("#onboarding-dialog")).to_contain_text("Basic")
    expect(get("#onboarding-dialog")).to_contain_text("Advanced")
    # Primary workflow first: choose project and agent, then start from a task.
    expect(get("#onboarding-start-title")).to_have_text("Start a session")
    expect(get("#onboarding-project")).to_have_value("/work/dingo")
    expect(get("#onboarding-agent option[value='codex']")).to_have_count(1)
    expect(get('#onboarding-dialog .onboarding-scenario-btn')).to_have_count(3)
    # One ready provider is enough, so provider setup starts closed.
    status = get("#onboarding-connections-status")
    assert page.eval_on_selector("#onboarding-connections", "el => el.open") is False
    expect(status).to_have_text("3 providers ready. One is enough.")
    get("#onboarding-connections summary").click()
    for adapter in ("claude", "codex", "opencode"):
        expect(get(f'[data-onboarding-adapter="{adapter}"] .auth-pill')).to_have_text("Ready")
    get('[data-onboarding-login="gemini"]').click()
    expect(get('[data-onboarding-adapter="gemini"] .auth-banner')).to_contain_text("Terminal opened for antigravity")
    assert last_post("/api/providers/login")[1] == {"provider": "antigravity"}
    get('[data-onboarding-verify="gemini"]').click()
    expect(get('[data-onboarding-adapter="gemini"]')).to_contain_text("Connected · OAuth")
    expect(status).to_contain_text("4 providers ready")
    assert "antigravity" in verify_calls

    # Wizard cannot be dismissed with Escape; choosing project/agent plus a
    # scenario completes setup and carries both choices into the draft.
    page.keyboard.press("Escape")
    expect(get("#onboarding-backdrop")).to_be_visible()
    get("#onboarding-project").fill("/work/infra")
    get("#onboarding-agent").select_option("claude")
    get('[data-onboarding-scenario="0"]').click()
    expect(get("#onboarding-backdrop")).to_be_hidden()
    expect(get("#welcome-view")).to_be_visible()
    expect(get("#welcome-project-name")).to_have_text("infra")
    expect(get("#pick-model")).to_have_attribute("title", re.compile("Claude"))
    expect(get("#main-input")).to_have_value(re.compile("failing tests", re.I))
    assert last_post("/api/onboarding")[1] == {"complete": True, "mode": "basic"}
    # The agent picked on first run becomes the whole Pack's provider.
    pack_roles = {
        body["role_model"]["role"]
        for url, body in posts
        if url.endswith("/api/settings") and (body.get("role_model") or {}).get("provider") == "claude"
    }
    assert pack_roles == {"alpha", "hunter", "scout", "watchdog"}, pack_roles

    # Reopen from Settings > General: all providers ready collapses provider
    # setup behind the summary until the user expands it.
    open_settings(page)
    expect(get("#settings-page")).to_be_visible()
    get("#settings-setup-wizard-btn").click()
    expect(get("#onboarding-backdrop")).to_be_visible()
    expect(get("#settings-page")).to_be_hidden()
    assert last_post("/api/onboarding")[1] == {"complete": False, "mode": "basic"}
    assert page.eval_on_selector("#onboarding-connections", "el => el.open") is False
    expect(get("#onboarding-connections-status")).to_contain_text("4 providers ready")
    expect(get('[data-onboarding-adapter="gemini"]')).to_be_hidden()
    get("#onboarding-connections summary").click()
    expect(get('[data-onboarding-adapter="gemini"]')).to_be_visible()
    get("#onboarding-skip-btn").click()
    expect(get("#onboarding-backdrop")).to_be_hidden()
    assert last_post("/api/onboarding")[1] == {"complete": True, "mode": "basic"}

    # Reopen again; Advanced closes immediately into the workspace.
    open_settings(page)
    get("#settings-setup-wizard-btn").click()
    expect(get("#onboarding-backdrop")).to_be_visible()
    get("#onboarding-advanced-btn").click()
    expect(get("#onboarding-backdrop")).to_be_hidden()
    expect(get("#settings-page")).to_be_hidden()
    assert last_post("/api/onboarding")[1] == {"complete": True, "mode": "advanced"}
    onboarding_state.update(complete=True, mode="basic")


def check_first_run_with_little(page):
    """First run with no tool, with one tool, and on a computer that is not a Mac."""
    get = page.locator
    saved = [dict(p) for p in providers_state]

    def wizard(**ready):
        for p in providers_state:
            on = ready.get(p["id"], False)
            p.update(available=on, cli_installed=on if p["auth_kind"] != "api_key" else None,
                     status="Logged in" if on else "API key missing" if p["auth_kind"] == "api_key" else "Not installed",
                     auth_source="cli" if on else "none",
                     install_url=None if p["auth_kind"] == "api_key" else f"https://example.test/{p['id']}/install")
        onboarding_state.update(complete=False, mode="basic")
        page.reload()
        expect(get("#onboarding-backdrop")).to_be_visible()

    status = get("#onboarding-connections-status")
    claude = get('[data-onboarding-adapter="claude"]')

    # OpenCode alone is enough, and it is the agent that starts.
    wizard(opencode=True)
    expect(status).to_have_text("1 provider ready. One is enough.")
    expect(get("#onboarding-agent")).to_have_value("opencode")
    assert page.eval_on_selector("#onboarding-connections", "el => el.open") is False

    # Nothing installed: a sign-in would need the tool, so the way to get it is shown.
    wizard()
    expect(status).to_have_text("Connect one to start")
    expect(get("#onboarding-agent")).to_have_value("")
    expect(get("[data-onboarding-login]")).to_have_count(0)
    expect(claude.locator(".auth-install a")).to_have_attribute("href", "https://example.test/claude/install")
    expect(claude.get_by_role("button", name="Copy the address")).to_be_visible()

    # A key makes Claude ready, and Dingo picks it.
    get('[data-onboarding-key-toggle="claude"]').click()
    key = get('[data-onboarding-key-input="claude"]')
    expect(key).to_be_focused()
    key.fill("sk-ant-wizard")
    get('[data-onboarding-key-save="claude"]').click()
    expect(claude.locator(".auth-banner")).to_contain_text("API key saved")
    assert last_post("/api/keys")[1] == {"provider": "anthropic", "api_key": "sk-ant-wizard"}
    expect(claude.locator(".auth-pill")).to_have_text("Ready")
    expect(status).to_have_text("1 provider ready. One is enough.")
    expect(get("#onboarding-agent")).to_have_value("anthropic")

    # No key store, no terminal to open, no way to stay awake: say so and offer what works.
    machine.update(key_store=None, awake=False, terminal=False)
    try:
        wizard()
        get('[data-onboarding-key-toggle="claude"]').click()
        expect(claude).to_contain_text("Set ANTHROPIC_API_KEY in your environment")
        expect(claude.locator("input")).to_have_count(0)
        next(p for p in providers_state if p["id"] == "claude").update(cli_installed=True, status="Installed, not signed in")
        get("#onboarding-refresh-btn").click()
        get('[data-onboarding-login="claude"]').click()
        expect(claude.locator(".auth-banner .auth-cmd")).to_have_text("claude login")
        expect(claude.get_by_role("button", name="Copy the command")).to_be_visible()
        expect(get("#toast-host")).not_to_contain_text("Sign-in")
        get("#onboarding-skip-btn").click()

        page.fill("#main-input", "/caf")
        expect(get("body")).not_to_contain_text("Keep Mac awake")
        page.fill("#main-input", "/caffeinate")
        page.press("#main-input", "Enter")
        expect(page.get_by_text("Dingo can keep only a Mac awake.")).to_be_visible()
        page.fill("#main-input", "/key anthropic sk-ant-nowhere")
        page.press("#main-input", "Enter")
        expect(page.get_by_text("Key not saved")).to_be_visible()
        assert last_post("/api/keys")[1]["api_key"] == "sk-ant-wizard"
        page.fill("#main-input", "/quota")
        page.press("#main-input", "Enter")
        expect(get("#settings-quota-host")).to_contain_text("What this computer used")
        page.click("#auth-btn")
        page.click("#endpoint-profiles summary")
        expect(get("#endpoint-url")).to_be_visible()
        expect(get("#endpoint-key-field")).to_be_hidden()
        anthropic = get('[data-auth-provider="anthropic"]')
        anthropic.get_by_role("button", name="Set up").click()
        expect(anthropic).to_contain_text("Set ANTHROPIC_API_KEY in your environment")
        expect(anthropic.locator("input")).to_have_count(0)
        expect(get("#settings-page")).not_to_contain_text("Keychain")
        page.keyboard.press("Escape")
    finally:
        machine.update(key_store="macOS Keychain", awake=True, terminal=True)
        providers_state[:] = saved
        keys_state["anthropic"].update(status="Not set", configured=False)
        onboarding_state.update(complete=True, mode="basic")

    # A persona follows a request for its style, not a word that contains the trigger.
    page.reload()
    for text, shown in (("run the deep dives", False), ("Just a quick fixture", False), ("Just a quick fix.", True)):
        page.fill("#main-input", text)
        expect(get("#composer-soul-bar .soul-pill")).to_have_count(1 if shown else 0)
    page.fill("#main-input", "")


def check_desktop_welcome_and_composer(page):
    get = page.locator

    def choose_project():
        # The last picker fades out for a moment, and its field would take the text.
        expect(get("#welcome-project")).to_have_count(0)
        page.click("#welcome-project-btn")

    page.fill("#main-input", "")
    assert page.eval_on_selector("#welcome-view", "el => getComputedStyle(el).display") != "none"
    expect(get("#welcome-view")).to_be_visible()
    expect(get(".run-list-empty")).to_contain_text("No sessions yet")
    expect(get("#welcome-view h1")).to_have_text("What should the pack work on?")
    expect(get("#welcome-view [data-welcome-scenario]")).to_have_count(3)
    # The project is picked by name; a folder path that is new works too.
    expect(get("#welcome-project-name")).to_have_text("infra")
    choose_project()
    page.fill("#welcome-project", r"C:\Users\Ayşe Nur\shop")
    page.press("#welcome-project", "Enter")
    expect(get("#welcome-project-name")).to_have_text("shop")
    expect(get("#welcome-project")).to_have_count(0)
    choose_project()
    expect(get("#welcome-project")).to_be_focused()
    page.fill("#welcome-project", "/work/dingo")
    page.press("#welcome-project", "Enter")
    expect(get("#welcome-project-name")).to_have_text("dingo")
    # The window of the system chooses a folder too, and the list keeps it for the next time.
    # Dingo opens that window on macOS and Windows only.
    window = page.evaluate("/^(Mac|Win)/.test(navigator.platform)")
    chosen = {"path": None}
    page.route("**/api/projects/pick", lambda route: route.fulfill(json=chosen))
    shop = "/Users/pat/Desktop/shop front"
    for path, name in ((None, "dingo"), (shop, "shop front")):
        chosen["path"] = path
        choose_project()
        if window:
            with page.expect_response("**/api/projects/pick") as asked:
                page.click("#welcome-project-pick")
            assert asked.value.request.post_data_json == {"current": "/work/dingo"}
        else:
            expect(get("#welcome-project-pick")).to_have_count(0)
            if path:
                page.fill("#welcome-project", path)
                page.press("#welcome-project", "Enter")
        expect(get("#welcome-project-name")).to_have_text(name)
        page.keyboard.press("Escape")
    choose_project()
    folder = get(".pop:not(.bye) .opt", has_text=shop)
    expect(folder).to_have_count(1)
    page.fill("#welcome-project", "/work/dingo")
    page.press("#welcome-project", "Enter")
    choose_project()
    expect(folder).to_be_visible()
    page.keyboard.press("Escape")
    # The home folder is no project: the first message asks for a folder and waits for it.
    page.evaluate("localStorage.removeItem('dingo.folders')")
    status_state.update(cwd_is_home=True)
    refresh(page)
    expect(get("#welcome-project-name")).to_have_text("Choose a project folder")
    page.fill("#main-input", "Look around")
    before = len([p for p in posts if p[0].endswith("/api/runs")])
    chosen["path"] = None
    if window:
        with page.expect_response("**/api/projects/pick"):
            page.press("#main-input", "Enter")
    else:
        page.press("#main-input", "Enter")
        page.fill("#welcome-project", shop)
        page.press("#welcome-project", "Enter")
    expect(get("#main-input")).to_have_value("Look around")
    assert len([p for p in posts if p[0].endswith("/api/runs")]) == before
    chosen["path"] = shop
    with page.expect_request(lambda q: q.method == "POST" and q.url.endswith("/api/runs")) as started:
        page.press("#main-input", "Enter")
    assert started.value.post_data_json["project_root"] == shop
    # Somebody who wants the home folder can still choose it.
    page.evaluate("localStorage.removeItem('dingo.folders')")
    choose_project()
    page.fill("#welcome-project", "/work/dingo")
    page.press("#welcome-project", "Enter")
    expect(get("#welcome-project-name")).to_have_text("dingo")
    status_state.pop("cwd_is_home")
    refresh(page)
    page.unroute("**/api/projects/pick")
    # Model and effort chosen before the first message travel with it.
    page.click("#pick-model")
    page.click('.pop [data-model="claude-opus-5-6"]')
    expect(get("#pick-model")).to_contain_text("Opus 5.6")
    page.click("#pick-effort")
    page.click('.pop [data-effort="high"]')
    page.fill("#main-input", "try it")
    with page.expect_request(lambda q: q.method == "POST" and q.url.endswith("/api/runs")) as started:
        page.press("#main-input", "Enter")
    body = started.value.post_data_json
    assert (body["provider"], body["model"], body["effort"], body["no_review"]) == (
        "claude", "claude-opus-5-6", "high", False), body
    # A suggestion fills the composer and focuses it for immediate editing/send.
    get('[data-welcome-scenario="0"]').click()
    expect(get("#main-input")).to_be_focused()
    expect(get("#main-input")).to_have_value(re.compile("failing tests", re.I))
    page.fill("#main-input", "")

    # Images, plan mode and persona sit behind +; Escape gives the focus back.
    add = get("#composer-add-btn")
    expect(add).to_have_attribute("aria-expanded", "false")
    press(add)
    expect(add).to_have_attribute("aria-expanded", "true")
    expect(get("#attach-btn")).to_be_visible()
    get("#plan-mode-btn").click()
    expect(get("#plan-tag")).to_be_visible()
    get("#plan-tag button").click()
    expect(get("#plan-tag")).to_have_count(0)
    press(add)
    page.keyboard.press("Escape")
    expect(get(".pop:not(.bye)")).to_have_count(0)
    expect(add).to_be_focused()

    # Desktop window sizes and both themes keep the start flow inside the viewport.
    for width, height in ((1440, 900), (1024, 768), (900, 600)):
        page.set_viewport_size({"width": width, "height": height})
        expect(get("#welcome-view")).to_be_visible()
        expect(get("#welcome-project-btn")).to_be_visible()
        expect(get("#main-send-btn")).to_be_in_viewport()
        metrics = page.evaluate("""() => {
          const shell = document.querySelector('.welcome-box');
          return {
            docOverflow: document.documentElement.scrollWidth - window.innerWidth,
            shellOverflow: shell ? shell.scrollWidth - shell.clientWidth : 0,
          };
        }""")
        assert metrics["docOverflow"] <= 1, (width, metrics)
        assert metrics["shellOverflow"] <= 1, (width, metrics)
    for theme in ("light", "dark"):
        if page.eval_on_selector("html", "el => el.dataset.theme") != theme:
            open_settings(page)
            page.click("#theme-btn")
            page.keyboard.press("Escape")
        assert page.eval_on_selector("html", "el => el.dataset.theme") == theme
        expect(get("#welcome-view")).to_be_visible()
        expect(get("#welcome-view h1")).to_be_visible()
    page.set_viewport_size({"width": 1440, "height": 900})

    # With no connected provider, the workspace surface names the missing
    # prerequisite and opens setup directly instead of letting a session fail.
    saved_providers = [dict(p) for p in providers_state]
    for p in providers_state:
        p.update(
            available=False,
            live=False,
            status="API key missing" if p["auth_kind"] == "api_key" else "Not logged in",
            auth_source="none",
        )
    page.reload()
    expect(get("#welcome-view")).to_be_visible()
    callout = get("#welcome-setup-callout")
    expect(callout).to_be_visible()
    expect(callout).to_contain_text("No agent is connected yet")
    get("#welcome-setup-btn").click()
    expect(get("#onboarding-backdrop")).to_be_visible()
    expect(get("#onboarding-connections-status")).to_have_text("Connect one to start")
    get("#onboarding-skip-btn").click()
    expect(get("#onboarding-backdrop")).to_be_hidden()
    providers_state[:] = saved_providers
    page.reload()
    expect(get("#welcome-view")).to_be_visible()
    expect(get("#welcome-setup-callout")).to_be_hidden()

    # Reopening setup while a session is active must keep that session.
    runs.append(session("Zephyr", "Keep active session", "running"))
    try:
        page.reload()
        expect(get(".run-title")).to_have_text("Zephyr")
        open_settings(page)
        expect(get("#settings-page")).to_be_visible()
        get("#settings-setup-wizard-btn").click()
        expect(get("#onboarding-backdrop")).to_be_visible()
        get("#onboarding-finish-btn").click()
        expect(get("#onboarding-backdrop")).to_be_hidden()
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get("#welcome-view")).to_be_hidden()
    finally:
        runs.pop()
    page.reload()
    expect(get("#welcome-view")).to_be_visible()


def check_maintenance_scope(page):
    def maintenance(route):
        def item(cid, output):
            return dict(check=dict(id=cid, name=cid, category="dependencies", command=cid, schedule="0 3 * * *"),
                        last_result=dict(check_id=cid, passed=False, exit_code=1, duration_ms=42, output_tail=output))
        route.fulfill(json=dict(is_home=True,has_config=False,items=[
            item("npm-audit", "11 vulnerabilities (3 moderate, 8 high)"),
            item("npm-outdated", "Package Current Wanted Latest Location"),
            item("npm-test", "npm error missing script")]))
    page.route("**/api/maintenance?*",maintenance)
    page.click("#tab-checks")
    card=page.locator("#maintenance-card")
    expect(card).to_contain_text("Select a project")
    expect(page.locator("#maint-run-all-btn")).to_be_disabled()
    card.locator("select").select_option("/work/dingo")
    expect(card).to_contain_text("security findings")
    expect(card).to_contain_text("11 vulnerabilities")
    expect(card).to_contain_text("updates available")
    expect(card.locator(".status-pill").filter(has_text="failed")).to_have_count(1)
    page.unroute("**/api/maintenance?*",maintenance)
    to_chat(page)


QUESTION = dict(
    title="Where should files be converted?", recommended="provider", reversible=False,
    options=[
        dict(id="provider", label="In its own process", outcomes={"If a file is damaged": "Only the preview closes"},
             parts=dict(d="reads the file", w="converts here", p="shows it")),
        dict(id="inside", label="Inside Dingo", outcomes={"If a file is damaged": "Dingo may stop"},
             parts=dict(d="converts here", p="shows it")),
    ],
    diagram=dict(parts=[dict(id="d", label="Dingo"), dict(id="w", label="Provider"), dict(id="p", label="Preview")],
                 links=[{"from": "d", "to": "w"}, {"from": "w", "to": "p"}, {"from": "d", "to": "p"}]),
)


def decision(id, kind, body, status):
    return dict(id=id, run_id="vega", kind=kind, body=body, status=status, answer=None, due_ms=None,
                created_ms=NOW, resolved_ms=None, owner=dict(name="Vega", project_root="/work/dingo", can_try_both=True))


def check_decided_news(page):
    """A decision nobody has seen gives the menu a quiet sign beside the number, until it was on screen."""
    news, number = page.locator("#decided-news"), page.locator("#count-waiting")
    group = page.locator(".waiting-group").filter(has=page.locator('[data-decision="2"]'))
    expect(group.locator("h2")).to_contain_text("Assumptions")
    group.scroll_into_view_if_needed()
    expect(news).to_be_hidden()
    page.click("#tab-skills")
    before = number.text_content()
    found = dict(decided="Old entries are dropped", by="Hunter", found_by="Watchdog", work="x")
    waiting_decisions.append(decision(5, "assumption", found, "assumed"))
    refresh(page)
    expect(news).to_be_visible()
    expect(news).to_have_text("New assumptions")
    assert number.text_content() == before
    # Plain gray: amber would say that something waits for an answer.
    assert news.evaluate("""n => {
        const was = getComputedStyle(n).backgroundColor;
        n.style.background = 'var(--faint)';
        const gray = getComputedStyle(n).backgroundColor;
        n.style.background = '';
        return was === gray;
    }""")
    page.click("#tab-waiting")
    row = page.locator('#waiting-list .waiting-row[data-decision="5"]')
    row.scroll_into_view_if_needed()
    expect(row.locator("small")).to_contain_text("Hunter, ")
    expect(news).to_be_hidden()
    page.reload()
    expect(page.locator(".run-title")).to_have_text("Zephyr")
    expect(news).to_be_hidden()
    waiting_decisions.pop()
    refresh(page)
    page.click("#tab-waiting")


def check_decisions(page):
    get = page.locator
    number = get("#count-waiting")
    before = int(number.text_content() or 0)
    waiting_decisions.extend([
        decision(1, "question", QUESTION, "open"),
        decision(2, "assumption", dict(decided="Reports use A4", because="All others do.", instead="Use Letter"), "assumed"),
        decision(3, "question", dict(title="Which language?", recommended="en", reversible=True, options=[
            dict(id="en", label="English"), dict(id="tr", label="Turkish")]), "assumed"),
    ])
    asked = dict(title="Which days?", recommended="", reversible=False, live=True, many=True, options=[
        dict(id="o0", label="Monday"), dict(id="o1", label="Tuesday"), dict(id="o2", label="Friday")])
    waiting_decisions.append(decision(9, "question", asked, "open"))
    refresh(page)
    page.click("#tab-waiting")
    days = get('#waiting-list .decision[data-decision="9"]')
    days.get_by_role("button", name="Send answer").click()
    expect(days.get_by_role("status")).to_have_text("Choose an answer or add a note.")
    for day in ("o0", "o1", "o2"):
        days.locator(f'.choice[data-option="{day}"]').click()
    days.get_by_role("button", name="Send answer").click()
    assert last_post("/api/decisions/9")[1]["options"] == ["o0", "o1", "o2"]
    refresh(page)
    # What the agent already did does not count as waiting.
    expect(number).to_have_text(str(before + 1))
    page.click("#tab-waiting")
    check_decided_news(page)
    card = get('#waiting-list .decision[data-decision="1"]')
    part = lambda id: card.locator(f'.part[data-part="{id}"]')
    expect(part("w")).to_have_class(re.compile(r"\bon\b"))
    # The link past the agent has its own way, so no line crosses a part.
    boxes = {id: part(id).bounding_box() for id in "dwp"}
    assert boxes["w"]["y"] > boxes["d"]["y"] + boxes["d"]["height"], boxes
    card.locator('.choice[data-option="inside"]').click()
    expect(part("w")).not_to_have_class(re.compile(r"\bon\b"))
    expect(part("d")).to_contain_text("converts here")
    expect(card.locator(".outcomes")).to_contain_text("Dingo may stop")
    part("d").click()
    card.locator("textarea").fill("Keep it small")
    # A poll must not take away what is being typed.
    refresh(page)
    page.wait_for_timeout(200)
    expect(card.locator("textarea")).to_have_value("Keep it small")
    card.get_by_role("button", name="Try two ways").click()
    card.get_by_role("button", name="Send answer").click()
    expect(card.get_by_role("status")).to_have_text("Choose a second way first.")
    card.locator('.choice[data-option="provider"]').click()
    card.get_by_role("button", name="Send answer").click()
    expect(card).to_have_count(0)
    assert last_post("/api/decisions/1")[1] == dict(
        action="answer", options=["inside", "provider"], note="", parts=dict(d="Keep it small"))
    expect(number).to_have_text(str(before) if before else "")
    made = get('#waiting-list .waiting-row[data-decision="2"]')
    # Another assumption arrives while the user is typing a correction.
    made.get_by_role("button", name="Something else").click()
    made.locator("input").fill("Use A5")
    waiting_decisions.append(decision(4, "assumption", dict(decided="Rows are sorted by date"), "assumed"))
    refresh(page)
    expect(get('#waiting-list .waiting-row[data-decision="4"]')).to_be_visible()
    expect(made.locator("input")).to_have_value("Use A5")
    expect(made.locator("input")).to_be_focused()
    waiting_decisions.pop()
    made.get_by_role("button", name="Do this instead: Use Letter").click()
    expect(made).to_have_count(0)
    assert last_post("/api/decisions/2")[1] == dict(action="answer", note="Use Letter")
    # The page has to know that number 4 is gone: a list that changes folds an opened question.
    refresh(page)
    expect(get('#waiting-list .waiting-row[data-decision="4"]')).to_have_count(0)
    get("#waiting-list").get_by_role("button", name="Look again").click()
    late = get('#waiting-list .decision[data-decision="3"]')
    expect(late.get_by_role("button", name="Keep it")).to_be_visible()
    late.locator('.choice[data-option="tr"]').click()
    late.get_by_role("button", name="Change it").click()
    expect(late).to_have_count(0)
    # A result leaves the list for good once it was looked at.
    failed = get("#waiting-list .waiting-row").filter(has_text="Orion")
    failed.get_by_role("button", name="Dismiss").click()
    expect(failed).to_have_count(0)
    size = page.viewport_size
    page.set_viewport_size(dict(width=900, height=600))
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    page.set_viewport_size(size)
    to_chat(page)
    posts.clear()


CONTRAST = """() => {
  const css = getComputedStyle(document.documentElement);
  const light = n => { const m = css.getPropertyValue(n).trim().match(/^#(..)(..)(..)$/).slice(1)
    .map(h => parseInt(h, 16) / 255).map(v => v <= .04045 ? v / 12.92 : ((v + .055) / 1.055) ** 2.4);
    return .2126 * m[0] + .7152 * m[1] + .0722 * m[2]; };
  const ratio = (a, b) => { const x = light(a), y = light(b); return (Math.max(x, y) + .05) / (Math.min(x, y) + .05); };
  const pairs = [['--on-accent', '--accent'], ['--on-red', '--red-solid'], ['--green', '--diff-add-bg'], ['--red', '--diff-del-bg']];
  for (const s of ['--desk', '--sheet', '--card'])
    for (const t of ['--text', '--text-2', '--muted', '--faint', '--accent-text', '--green', '--red', '--amber', '--sky', '--violet']) pairs.push([t, s]);
  return pairs.filter(p => ratio(...p) < 4.5).map(p => p.join(' on ') + ' ' + ratio(...p).toFixed(2));
}"""


def check_palettes(page):
    """Every palette stays readable, in both modes, and so does whatever a person imports."""
    get = page.locator
    mode = lambda: page.evaluate("document.documentElement.dataset.theme")
    start = mode()
    open_settings(page)
    names = get(".palette").evaluate_all("all => all.map(b => b.dataset.palette)")
    assert len(names) >= 6
    for name in names:
        page.click(f'.palette[data-palette="{name}"]')
        for _ in range(2):
            page.click("#theme-btn")
            assert page.evaluate(CONTRAST) == [], f"{name} {mode()}"
    # The file calls itself dark, its background is light, and its text is too pale.
    page.click("#palette-import")
    get(".theme-pick .file-row").click()
    expect(get('.palette[data-palette="own-quiet"]')).to_have_attribute("aria-pressed", "true")
    assert (mode(), page.evaluate(CONTRAST)) == ("light", [])
    # A theme with one mode gives way when the other mode is chosen.
    page.click("#theme-btn")
    expect(get('.palette[data-palette="dingo"]')).to_have_attribute("aria-pressed", "true")
    page.get_by_label("Remove Quiet").click()
    expect(get('.palette[data-palette="own-quiet"]')).to_have_count(0)
    page.click("#theme-system")
    page.emulate_media(color_scheme="light")
    expect(page.locator("html")).to_have_attribute("data-theme", "light")
    page.emulate_media(color_scheme="dark")
    expect(page.locator("html")).to_have_attribute("data-theme", "dark")
    page.click("#theme-system")
    if mode() != start:
        page.click("#theme-btn")
    assert page.evaluate("document.documentElement.getAttribute('style') || ''") == ""
    page.keyboard.press("Escape")


def check_load(page):
    """CPU and RAM stand side by side, and a high number changes color."""
    pill = page.locator("#load-pill")
    expect(pill.locator("span")).to_have_text(["CPU 97%", "RAM 78%"], timeout=8000)
    expect(pill.locator("span").nth(0)).to_have_class("full")
    expect(pill.locator("span").nth(1)).to_have_class("high")
    pill.click()
    expect(page.locator(".load-row")).to_contain_text("CPU 61%, RAM 12%")
    page.keyboard.press("Escape")
    machine_load.update(cpu=12, ram=40)
    expect(pill.locator(".high, .full")).to_have_count(0, timeout=8000)


def check_past_decisions(page):
    get = page.locator
    past_decisions[:] = [
        dict(decision(7, "question", QUESTION, "answered"), answer=dict(action="answer", options=["inside"], note="Keep it small", parts={}), resolved_ms=NOW),
        dict(decision(8, "question", QUESTION, "accepted"), answer=dict(action="accept"), resolved_ms=NOW),
    ]
    page.click("#tab-waiting")
    page.click("#waiting-view-past")
    rows = get("#waiting-list .waiting-row")
    expect(rows.nth(0)).to_contain_text("Inside Dingo. Keep it small")
    expect(rows.nth(1)).to_contain_text("In its own process")
    past_decisions.pop(0)
    rows.nth(0).get_by_role("button", name="Forget").click()
    expect(rows).to_have_count(1)
    assert last_post("/api/decisions/7")[1] == dict(action="forget")
    page.click("#waiting-view-now")
    expect(get("#waiting-project")).to_be_hidden()
    to_chat(page)
    posts.clear()


def check_change_kinds(page):
    """A branch is sorted by what a watchdog has to look at first."""
    was = list(diff_review_files)
    names = ["README.md", "src/app.ts", "src/app.test.ts", "db/migrations/001_users.sql", "package.json",
             ".github/workflows/ci.yml", "AGENTS.md", "config/app.toml", "web/dist/app.min.js"]
    diff_review_files[:] = [dict(was[0], path=n) for n in names]
    page.click("#tab-diff")
    refresh(page)
    kinds = page.locator("#diff-files .diff-kind")
    expect(kinds).to_have_count(9)
    assert [k.split("1 file")[0].strip() for k in kinds.all_inner_texts()] == [
        "Database changes", "Code", "Settings", "Dependencies", "Build and release",
        "Agent instructions", "Tests", "Docs", "Generated"]
    expect(kinds.first.locator("xpath=following-sibling::*[1]")).to_have_attribute("data-path", "db/migrations/001_users.sql")
    diff_review_files[:] = was
    to_chat(page)


def check_skill_usage(page):
    get = page.locator
    page.click("#tab-skills")
    page.click("#skills-view-usage")
    shell = get("#skills-shell")
    on = sum(1 for s in skills_state["skills"] if not s.get("disabled"))
    first = next(s["name"] for s in skills_state["skills"] if not s.get("disabled"))
    expect(shell.locator("h2")).to_have_text(re.compile(rf"\d+ of {on} skills were not used"))
    expect(shell.locator(".skill-line").filter(has_text="docs")).to_contain_text("not used")
    expect(shell.locator(".skill-line", has_text=first).first).to_be_visible()
    page.click("#skills-view-list")
    expect(get("#skills-search-input")).to_be_visible()
    to_chat(page)
    posts.clear()


def check_files(page):
    get = page.locator
    to_chat(page)
    refresh(page)
    strip = get("#run-files")
    # Only what the session made is offered under the chat.
    expect(strip.locator(".btn-secondary")).to_have_text(["Stock.xlsx", "offer.docx"])
    strip.get_by_role("button", name="Stock.xlsx").click()
    view = get("#files-view")
    cell = view.locator(".sheet td").nth(3)
    expect(cell).to_have_text("14.50")
    # The chat is narrow next to an open file; the usage must not run into CPU and RAM.
    room = page.evaluate("""() => document.getElementById('load-pill').getBoundingClientRect().left
      - Math.max(...[...document.querySelectorAll('#usage-summary > span')].map(n => n.getBoundingClientRect().right))""")
    assert room >= 0, room
    # A color without text is shown as it is; a sheet can be a drawing.
    expect(view.locator(".sheet td").nth(1)).to_have_css("background-color", "rgb(219, 39, 119)")
    cell.click()
    note = view.get_by_label("What should change?")
    note.fill("Use euros")
    note.press("Enter")
    expect(view.locator(".file-marks li")).to_contain_text("cell B2 on sheet Stock: Use euros")
    view.get_by_role("button", name="Send to").click()
    expect(view.locator(".file-marks li")).to_have_count(0)
    # The session is busy, so the notes wait and go out with its next turn.
    was, runs[1]["status"] = runs[1]["status"], "completed"
    with page.expect_request(lambda r: r.url.endswith("/zephyr/follow")) as sent:
        refresh(page)
    prompt = sent.value.post_data_json["prompt"]
    assert "Please change this file: /work/dingo/out/Stock.xlsx" in prompt
    assert '- cell B2 on sheet Stock ("14.50 (formula =A1*2)"): Use euros' in prompt, prompt
    runs[1]["status"] = was
    refresh(page)
    # Nothing a document carries can run, load or link anywhere.
    view.get_by_label("All files").click()
    view.locator(".file-row", has_text="offer.docx").click()
    expect(view.locator(".file-page h1")).to_have_text("Offer")
    expect(view.locator(".file-page :is(script, a, img, [onclick], [style])")).to_have_count(0)
    assert page.evaluate("window.hacked") is None
    view.get_by_label("All files").click()
    view.locator(".file-row", has_text="notes.md").click()
    view.get_by_role("button", name="Edit").click()
    view.get_by_label("Text of notes.md").fill("# Notes\n\nBetter")
    # Unsaved text is not lost by going back.
    view.get_by_label("All files").click()
    page.get_by_role("button", name="Keep editing").click()
    # Neither is it lost to another file, or to a look at another session.
    strip.get_by_role("button", name="Stock.xlsx").click()
    page.get_by_role("button", name="Keep editing").click()
    get('.run-row[data-run-id="orion"]').click()
    expect(view.get_by_label("Text of notes.md")).to_have_count(0)
    get('.run-row[data-run-id="zephyr"]').click()
    if not view.is_visible():
        page.click("#toggle-right-btn")
        page.click("#panel-tab-files")
    expect(view.get_by_label("Text of notes.md")).to_have_value("# Notes\n\nBetter")
    view.get_by_role("button", name="Save").click()
    expect(view.locator(".file-page")).to_contain_text("Better")
    assert last_post("/file")[1] == dict(text="# Notes\n\nBetter", version="v1")
    view.get_by_label("All files").click()
    page.click("#close-right-btn")
    posts.clear()


def check_features(page):
    get = page.locator
    open_settings(page)
    page.click("#settings-nav-features")
    expect(get("#feature-questions-wait_minutes")).to_have_count(0)
    # This one is always on, so it has a choice and no switch.
    expect(get("#feature-compact")).to_have_count(0)
    get("#feature-compact-percent").select_option("50")
    expect(get("#feature-compact-percent")).to_have_value("50")
    get("#feature-questions-no_answer").select_option("timeout")
    expect(get("#feature-questions-wait_minutes")).to_be_visible()
    get("#feature-questions").click()
    expect(get("#feature-questions")).to_have_attribute("aria-pressed", "false")
    expect(get("#feature-questions-no_answer")).to_have_count(0)
    press(get("#feature-questions"))
    expect(get("#feature-questions")).to_be_focused()
    page.keyboard.press("Escape")
    posts.clear()


ROUTINE_NOW = datetime(2026, 12, 24, 17, 31)


def week_time(day, clock):
    """Unix time of a day in the week of ROUTINE_NOW, 0 is Monday."""
    hour, minute = map(int, clock.split(":"))
    return int((ROUTINE_NOW.replace(hour=hour, minute=minute, second=0) + timedelta(days=day - 3)).timestamp())


def routine_data():
    """A week with every kind of run, as `GET /api/routines?from=&to=` answers."""
    def routine(key, name, bot, cron, planned=(), **more):
        return dict(dict(id=key, name=name, bot=bot, project="/work/dingo", cron=cron, at=None, prompt="Look at " + name + ".",
                         author="user", enabled=True, queued=False, next=planned[0] if planned else None,
                         often=False, planned=list(planned), skipped=[], history=[]), **more)

    def run(key, due, late=0, **more):
        return dict(dict(routine=key, due=due, started=due + late, run_id="vega", error=None, status="completed", missed=False), **more)

    runs = [run("review", week_time(d, "09:00")) for d in range(4)] + [
        run("tests", week_time(0, "02:00")),
        run("tests", week_time(1, "02:00"), run_id=None, status=None, error="Missed", missed=True),
        run("tests", week_time(2, "02:00"), late=22320),
        run("tests", week_time(3, "02:00"), status="failed", run_id="orion", error="agent <b>exited</b> with code 1"),
        run("triage", week_time(3, "17:30"), status="running"),
        run("notes", week_time(2, "15:00"), status="ready_for_merge"),
        run("main", week_time(1, "10:30"), run_id=None, status=None, error="Project unavailable"),
    ]
    routines = [
        routine("review", "Morning review", "watchdog", "0 9 * * 1-5", [week_time(4, "09:00")]),
        routine("tests", "Nightly tests", "hunter", "0 2 * * *", [week_time(d, "02:00") for d in (4, 5, 6)]),
        routine("triage", "Sort new issues", "scout", "30 17 * * 1,4", project=None, next=week_time(7, "17:30")),
        routine("demo", "Prepare the demo", "alpha", "0 18 24 12 *", [week_time(3, "18:00")], at=week_time(3, "18:00")),
        routine("notes", "Release notes draft", "alpha", "0 15 23 12 *", at=week_time(2, "15:00"), enabled=False),
        routine("main", "Watch main", "watchdog", "*/30 * * * *", often=True, next=week_time(3, "18:00")),
        routine("cost", "Weekly cost report", "alpha", "0 10 1 * *", enabled=False),
    ]
    for item in routines:
        item["history"] = [r for r in reversed(runs) if r["routine"] == item["id"] and not r["missed"]]
    return dict(routines=routines, runs=runs)


def check_routines(browser):
    data, sent, broken = routine_data(), [], []

    def item(key):
        return next(r for r in data["routines"] if r["id"] == key)

    def respond_routines(route):
        req = route.request
        assert req.headers.get("x-dingo-editor") == ACCESS_KEY
        query = parse_qs(urlparse(req.url).query)
        assert int(query["to"][0]) - int(query["from"][0]) in range(6 * 86400, 8 * 86400)
        if broken:
            return route.fulfill(status=400, json=dict(error="database is locked"))
        if req.method == "POST":
            body = req.post_data_json
            sent.append(body)
            if body["action"] == "skip":
                one = item(body["id"])
                if body["skip"]:
                    one["skipped"] = [one["planned"].pop(0)]
                else:
                    one["planned"].insert(0, one["skipped"].pop())
                one["next"] = one["planned"][0]
            if body["action"] == "enable":
                item(body["id"])["enabled"] = body["enabled"]
            if body["action"] == "delete":
                data["routines"].remove(item(body["id"]))
        return route.fulfill(json=data)

    page = browser.new_page(viewport={"width": 1360, "height": 860})
    page.set_default_timeout(4000)
    page.clock.set_fixed_time(ROUTINE_NOW)
    keep_errors(page, errors)
    page.route("**/*", respond)
    page.route("**/api/routines*", respond_routines)
    page.goto(PRIVATE_LINK)
    get = page.locator
    expect(get(".run-title")).to_have_text("Zephyr")
    page.click("#tab-routines")
    expect(get("#page-title")).to_have_text("Routines")
    expect(get(".rt-tools h2")).to_have_text("21–27 December")
    expect(get("#count-routines")).to_have_text("5")

    # The week: past runs with their result, planned runs, and one line for a frequent routine.
    day = get(".rt-day")
    expect(day).to_have_count(7)
    expect(day.nth(1)).to_contain_text("Missed")
    expect(day.nth(2)).to_contain_text("Late")
    expect(day.nth(2)).to_contain_text("Ready to merge")
    expect(day.nth(3)).to_contain_text("Failed")
    expect(day.nth(3)).to_contain_text("Working")
    expect(day.nth(3).locator(".rt-now")).to_have_text("17:31")
    expect(day.nth(3).locator(".rt-run.next")).to_contain_text("Prepare the demo")
    expect(day.nth(4).locator(".rt-run.next")).to_have_count(2)
    expect(get(".rt-week")).not_to_contain_text("Watch main")
    expect(get(".rt-often")).to_contain_text("Every 30 minutes")
    expect(get(".rt-often")).to_contain_text("1 failed this week")
    expect(get(".rt-note")).to_contain_text("Nightly tests failed today at 02:00.")

    # A failure explains itself in words and leads to its session.
    get(".rt-note").get_by_role("button", name="See what happened").click()
    box = get("#modal-box")
    expect(box).to_contain_text("The agent stopped before it was done.")
    expect(box.locator("details b")).to_have_count(0)
    # The next run can be left out, and taken back.
    box.get_by_role("button", name="Skip this run").click()
    expect(day.nth(4)).to_contain_text("Skipped")
    box.get_by_role("button", name="Run it after all").click()
    expect(box.get_by_role("button", name="Skip this run")).to_be_visible()
    assert [s["skip"] for s in sent] == [True, False]
    box.get_by_role("button", name="Run again").click()
    assert sent.pop() == dict(action="run", id="tests")

    # A day in the calendar starts a routine for that one day.
    page.keyboard.press("Escape")
    day.nth(5).hover()
    day.nth(5).get_by_role("button", name="Add a routine on Saturday").click()
    expect(get("#routine-pattern")).to_have_value("once")
    expect(get("#routine-hint")).to_contain_text("Runs once, Sat 26 Dec at 09:00")
    page.fill("#routine-name", "Weekend digest")
    page.fill("#routine-prompt", "Collect the news")
    page.fill("#routine-time", "10:15")
    page.click("#routine-save")
    expect(box).to_be_hidden()
    spec = sent.pop()["spec"]
    assert spec == dict(name="Weekend digest", bot=spec["bot"], prompt="Collect the news", at="2026-12-26T10:15"), spec
    # Today and an hour that has passed: the form says so.
    page.click("#routine-new")
    page.select_option("#routine-pattern", "once")
    expect(get("#routine-hint")).to_contain_text("Runs once, today at 18:00")
    page.fill("#routine-time", "08:00")
    expect(get("#routine-hint")).to_have_text("Choose a time in the future.")
    # Each way to repeat becomes one schedule.
    page.fill("#routine-name", "Review")
    page.fill("#routine-prompt", "Check updates")
    page.select_option("#routine-pattern", "weekdays")
    page.fill("#routine-time", "08:15")
    expect(get("#routine-hint")).to_have_text("Next: tomorrow at 08:15, Mon 28 Dec at 08:15, Tue 29 Dec at 08:15")
    page.click("#routine-save")
    expect(box).to_be_hidden()
    assert sent.pop()["spec"]["cron"] == "15 8 * * 1-5"
    page.click("#routine-new")
    page.fill("#routine-name", "Review")
    page.fill("#routine-prompt", "Check updates")
    page.select_option("#routine-pattern", "days")
    get(".rt-days").get_by_role("button", name="Sun").click()
    get(".rt-days").get_by_role("button", name="Tue").click()
    page.click("#routine-save")
    expect(box).to_be_hidden()
    chosen = sent.pop()["spec"]["cron"].split(" ")[4].split(",")
    assert {"0", "2"} <= set(chosen), chosen
    page.click("#routine-new")
    page.fill("#routine-name", "Watch")
    page.fill("#routine-prompt", "Check the build")
    page.select_option("#routine-pattern", "often")
    page.select_option("#routine-gap", "*/15 * * * *")
    page.click("#routine-save")
    expect(box).to_be_hidden()
    assert sent.pop()["spec"]["cron"] == "*/15 * * * *"

    # The list: what is on comes first, and a finished one has no switch.
    get(".rt-tools").get_by_role("button", name="List").click()
    row = get(".rt-row")
    expect(row).to_have_count(7)
    expect(row.last).to_contain_text("Finished")
    expect(row.last.locator(".switch")).to_have_count(0)
    expect(get(".rt-list")).to_contain_text("Once, today at 18:00")
    tests = row.filter(has_text="Nightly tests")
    expect(tests).to_contain_text("Last run failed")
    tests.locator(".switch").click()
    expect(tests).to_contain_text("Paused")
    assert sent.pop() == dict(action="enable", id="tests", enabled=False)
    # An own schedule stays as it was written.
    row.filter(has_text="Weekly cost report").get_by_role("button", name="More actions").click()
    get(".pop").get_by_role("menuitem", name="Edit").click()
    expect(get("#routine-cron")).to_have_value("0 10 1 * *")
    page.keyboard.press("Escape")
    row.filter(has_text="Watch main").get_by_role("button", name="More actions").click()
    page.keyboard.press("ArrowUp")
    page.keyboard.press("Enter")
    expect(box).to_contain_text("Delete “Watch main”?")
    box.get_by_role("button", name="Delete routine").click()
    expect(row).to_have_count(6)
    assert sent.pop() == dict(action="delete", id="main")

    # The smallest window cuts nothing off.
    page.set_viewport_size(SMALLEST_WINDOW)
    get(".rt-tools").get_by_role("button", name="Calendar").click()
    wide = page.evaluate("""() => [...document.querySelectorAll('#pane-routines *')]
        .filter(n => n.getBoundingClientRect().right > innerWidth + 1).map(n => n.className)""")
    assert not wide, wide
    page.set_viewport_size({"width": 1360, "height": 860})

    # Another week asks for its own runs; a failure keeps the page and says what to do.
    get(".rt-tools").get_by_role("button", name="Next week").click()
    expect(get(".rt-tools h2")).to_have_text("28 Dec – 3 Jan")
    expect(get(".rt-run.next")).to_have_count(0)
    broken.append(True)
    get(".rt-tools").get_by_role("button", name="Today").click()
    expect(get(".rt-note").first).to_contain_text("Routines could not be loaded.")
    broken.clear()
    get(".rt-note").get_by_role("button", name="Try again").click()
    expect(get("#routines-page")).not_to_contain_text("could not be loaded")

    data["routines"], data["runs"] = [], []
    page.reload()
    page.click("#tab-routines")
    expect(get(".rt-empty")).to_contain_text("No routines yet")
    get(".rt-ideas button").first.click()
    expect(get("#routine-name")).to_have_value("Morning review")
    expect(get("#routine-pattern")).to_have_value("weekdays")

    # The first session of all, started by a routine, does not take the page away.
    saved = runs[:]
    runs.clear()
    try:
        page.evaluate("sessionStorage.removeItem('dingo.session')")
        page.reload()
        expect(get("#welcome-view")).to_be_visible()
        page.click("#tab-routines")
        runs.extend(saved)
        expect(get("#run-list")).to_contain_text("Zephyr", timeout=8000)
        expect(get("#page-title")).to_have_text("Routines")
    finally:
        runs[:] = saved
    page.close()


def check_room(page):
    room = dict(id="review", name="Review", status="idle", turn=0, revision=0, members={"alpha":"Alpha","hunter":"Hunter"},
                queue=[], participants=[], approvals=[], objections={}, messages=[], notes=[])

    def respond_room(route):
        req = route.request
        assert req.headers.get("x-dingo-editor")
        if req.method == "POST":
            data = req.post_data_json
            if data["action"] == "create":
                assert sorted(data["members"]) == ["alpha", "hunter"]
            else:
                assert data["text"] == "@hunter check"
                room.update(revision=1, status="agreed", turn=2, participants=["alpha","hunter"],
                            approvals=["hunter","alpha"], proposal="Ship", notes=["Handshake · Ship"],
                            messages=[dict(sender="hunter",body="<b>Ship</b>",at=NOW)])
            return route.fulfill(json=dict(room=room))
        selected = "id=review" in req.url
        return route.fulfill(json=dict(rooms=[room] if selected else [],room=room if selected else None))

    page.route("**/api/rooms*",respond_room)
    page.click("#sb-mode-rooms")
    page.fill("#room-name","Review")
    page.check("#room-choices input[value=hunter]")
    page.click("#room-create-btn")
    editor=page.locator("#room-text")
    editor.fill("hello @")
    expect(page.locator("#room-mentions [role=option]")).to_have_count(3)
    editor.press("ArrowDown")
    editor.press("Tab")
    expect(editor).to_have_value("hello @hunter ")
    editor.fill("test@example.com")
    expect(page.locator("#room-mentions")).to_be_hidden()
    editor.fill("@ev")
    page.click("#room-mentions [role=option]")
    expect(editor).to_have_value("@everyone ")
    editor.fill("@hu")
    editor.press("Escape")
    expect(page.locator("#room-mentions")).to_be_hidden()
    editor.fill("@hun")
    editor.press("Enter")
    expect(editor).to_have_value("@hunter ")
    page.locator("#room-text").press_sequentially("check")
    page.click("#room-send")
    expect(page.locator("#room-state")).to_contain_text("Handshake")
    expect(page.locator("#room-log")).to_contain_text("<b>Ship</b>")
    expect(page.locator("#room-log b")).to_have_count(0)
    page.click("#room-notes")
    expect(page.locator("#room-log")).to_contain_text("Handshake · Ship")
    # Workspace pages stay reachable while the Rooms list is open.
    page.click("#tab-skills")
    expect(page.locator("#pane-skills")).to_be_visible()
    expect(page.locator("#room-panel")).to_be_hidden()
    page.click("#room-list button")
    expect(page.locator("#room-panel")).to_be_visible()
    expect(page.locator("#pane-skills")).to_be_hidden()
    page.click("#sb-mode-projects")
    expect(page.locator("#room-panel")).to_be_hidden()
    page.unroute("**/api/rooms*",respond_room)


def check_access_key(browser):
    """A tab without a valid key says how to get in, and sends nothing useful."""
    page = browser.new_page()
    calls, page_errors = [], []
    valid = [ACCESS_KEY]

    def server(route):
        request = route.request
        if "/api/" in request.url:
            calls.append(request.url)
            if request.headers.get("x-dingo-editor") != valid[0]:
                return route.fulfill(status=401, json={"error": "Open Dingo from its private link"})
        return respond(route)

    keep_errors(page, page_errors)
    page.route("**/*", server)
    locked = page.locator("#locked")

    page.goto("http://localhost/")
    expect(locked).to_contain_text("dingo web")
    expect(page.locator(".app")).to_be_hidden()
    assert calls == [], calls

    # Pasting the private link into that same tab is enough.
    page.goto(PRIVATE_LINK)
    expect(page.locator(".run-title")).to_have_text("Zephyr")
    expect(locked).to_be_hidden()
    assert ACCESS_KEY not in page.url
    page.reload()
    expect(page.locator(".run-title")).to_have_text("Zephyr")
    assert not any(ACCESS_KEY in url for url in calls)

    # A new server start has a new key, so the old tab locks.
    valid[0] = "another-key"
    page.locator("#refresh-btn").dispatch_event("click")
    expect(locked).to_be_visible()
    assert page.evaluate("sessionStorage.getItem('dingo.botEditor')") is None
    assert page_errors == [], page_errors
    page.close()


def check_dictation(browser):
    dictate(browser, check_dictation_draft)
    # The microphone of this one is quick: a second brings the sound of fifteen.
    dictate(browser, check_dictation_elsewhere, 15)


def dictate(browser, check, speed=1):
    page = browser.new_page(viewport={"width": 1360, "height": 860})
    page.set_default_timeout(5000)
    page.route("**/*", respond)
    # Worklet fetches bypass Playwright routing in Chromium.
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    class MicHandler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/mic.js":
                return self.send_error(404)
            self.send_response(200)
            self.send_header("Content-Type", "text/javascript")
            self.end_headers()
            post = "this.port.postMessage(this.buffer);"
            script = HTML.with_name("mic.js").read_text()
            assert script.count(post) == 1
            self.wfile.write(script.replace(post, post * speed).encode())

    with HTTPServer(("127.0.0.1", 0), MicHandler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            check(page, server.server_port)
        finally:
            server.shutdown()
            thread.join()
            page.close()


# Every frame is measured as it is painted: a fresh observer reports last before the paint.
WATCH_END = """id => { const s = document.getElementById(id), gaps = window.gaps = [];
    const seen = new ResizeObserver(() => gaps.push(-Math.round(s.scrollTop)));
    (function look() { seen.disconnect(); seen.observe(s); if (window.gaps === gaps) requestAnimationFrame(look); })(); }"""


# Where the text stood in each frame in which it was not at `top`. The page has its own observer, which runs first.
WATCH_PLACE = """top => { const s = document.getElementById('chat-scroll'), moved = window.moved = [];
    const seen = new ResizeObserver(() => { const at = Math.round(s.scrollHeight - s.clientHeight + s.scrollTop);
        if (window.moved === moved && s.clientHeight && Math.abs(at - top) > 1) moved.push(at); });
    seen.observe(s); seen.observe(s.firstElementChild); }"""


def check_live_words(page, target, box, mic):
    """The words stand in the box while somebody dictates, but they are not its text."""
    said, live, final = [None], [], [dict(json={"text": "Final words", "lang": "tr"})]
    layer = page.locator(".live-words")
    words = layer.locator("span").last

    def stream(route):
        query = parse_qs(urlparse(route.request.url).query)
        live.append((query["at"][0], query["id"][0], query.get("lang"), len(route.request.post_data_buffer or b"")))
        return route.fulfill(json={"text": said[0]})

    def voice(route):
        if route.request.method == "GET":
            return route.fulfill(json={"available": True, "ready": True})
        return route.fulfill(**final[0])

    def ended(count=1):
        for _ in range(60):
            if [piece[0] for piece in live].count("last") >= count:
                return
            page.wait_for_timeout(50)
        raise AssertionError(f"the live process was not ended: {live}")

    page.route("**/api/dictation", voice)
    page.route("**/api/dictation/live*", stream)
    page.evaluate("localStorage.removeItem('dingo.dictation.language')")

    # Faint, in place, and no part of the value. Typing goes on, and the box grows.
    said[0] = "one two"
    chat = "chat-scroll" if box.get_attribute("id") == "main-input" else "room-log"
    page.evaluate("id => { const s = document.getElementById(id); s.scrollTop = s.scrollHeight; }", chat)
    page.evaluate(WATCH_END, chat)
    box.fill("Typed")
    before = box.bounding_box()["height"]
    mic.click()
    expect(words).to_have_text("one two")
    expect(layer).to_have_attribute("aria-hidden", "true")
    expect(box).to_have_value("Typed")
    muted, typed = page.evaluate("""([layer, box]) => [getComputedStyle(layer).color, getComputedStyle(box).color]""",
        [layer.element_handle(), box.element_handle()])
    assert muted != typed
    place = page.evaluate("""([layer, box]) => {
        const words = layer.lastChild.getBoundingClientRect(), own = box.getBoundingClientRect();
        return [words.left - own.left, words.top - own.top];
    }""", [layer.element_handle(), box.element_handle()])
    assert place[0] > 30 and place[1] < 30, f"the words do not follow the typed text: {place}"
    box.press("End")
    page.keyboard.type(" more")
    expect(box).to_have_value("Typed more")
    expect(layer.locator("span").first).to_have_text("Typed more ", use_inner_text=False)
    said[0] = "a long sentence that goes on " * 12
    expect(words).to_contain_text("a long sentence")
    assert box.bounding_box()["height"] > before + 20, "the box did not grow"
    assert page.evaluate("""([layer, box]) => {
        const words = layer.getBoundingClientRect(), own = box.getBoundingClientRect();
        return Math.abs(words.top - own.top) < 1 && Math.abs(words.height - own.height) < 1 && layer.scrollTop === box.scrollTop;
    }""", [layer.element_handle(), box.element_handle()]), "the words do not lie over the box"

    # The whole recording has the last word, and the helper is told to end.
    mic.click()
    expect(box).to_have_value("Typed more Final words")
    expect(layer).to_have_count(0)
    assert box.evaluate("box => box.style.paddingBottom") == ""
    ended()
    assert live[0][0] == "first" and {piece[0] for piece in live[1:-1]} == {"next"}, live
    assert len({piece[1] for piece in live}) == 1 and live[0][2] is None, live
    heard = sum(piece[3] for piece in live) / 32000
    assert heard > 0.4, f"the helper heard only {heard:.2f} s"

    # The box grew and shrank while somebody spoke, and the chat above it never moved.
    gaps = page.evaluate("gaps")
    assert gaps and max(gaps) <= 1, gaps
    if chat == "chat-scroll":
        assert page.evaluate("s => s.scrollHeight > s.clientHeight", page.locator("#" + chat).element_handle())

    # A cancel leaves nothing behind. The language of the last text is the next guess.
    live.clear()
    said[0] = "never mind"
    mic.click()
    expect(words).to_have_text("never mind")
    page.keyboard.press("Escape")
    expect(layer).to_have_count(0)
    expect(box).to_have_value("Typed more Final words")
    ended()
    assert live[0][2] == ["tr"], live

    # When the final transcription fails, the live words are better than nothing.
    said[0] = "kept words"
    final[0] = dict(status=503, json={"error": "Local transcription failed. Try again."})
    box.fill("")
    mic.click()
    expect(words).to_have_text("kept words")
    mic.click()
    expect(box).to_have_value("kept words")
    expect(layer).to_have_count(0)
    expect(page.locator("#toast-host")).to_contain_text("Dingo kept the live words")

    # Without a stream it asks once and works as before.
    ended(2)
    live.clear()
    said[0] = None
    final[0] = dict(json={"text": "Final words"})
    box.fill("")
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.9")
    expect(layer).to_have_count(0)
    mic.click()
    expect(box).to_have_value("Final words")
    assert [piece[0] for piece in live if piece[0] != "last"] == ["first"], live
    page.unroute("**/api/dictation", voice)
    page.unroute("**/api/dictation/live*", stream)
    box.fill(target)


MICROPHONE = """
    Object.defineProperty(navigator, 'platform', { get: () => 'Win32' });
    navigator.mediaDevices.getUserMedia = async () => {
        const ctx = new AudioContext();
        const out = ctx.createMediaStreamDestination();
        const tone = ctx.createOscillator();
        const volume = ctx.createGain();
        volume.gain.value = window.testVolume ?? 1;
        tone.connect(volume).connect(out);
        tone.start();
        window.testTone = tone;
        window.testGain = volume.gain;
        window.testTrack = out.stream.getAudioTracks()[0];
        return out.stream;
    }"""


def check_dictation_elsewhere(page, port):
    """Dictation goes on while somebody looks elsewhere, and its words end where it began."""
    problems, recordings, quiet, said = [], [], [], []
    keep_errors(page, problems)

    def voice(route):
        if route.request.method == "GET":
            return route.fulfill(json={"available": True, "ready": True, "can_quiet": True})
        recordings.append(len(route.request.post_data_buffer) / 32000)
        text = said.pop(0) if said else "Hello Alpha"
        return route.fulfill(**(text if isinstance(text, dict) else dict(json={"text": text})))

    def hush(route):
        quiet.append(route.request.post_data_json["on"])
        return route.fulfill(json={"quiet": quiet[-1]})

    page.route("**/api/dictation", voice)
    page.route("**/api/dictation/quiet", hush)
    page.route("**/api/dictation/live*", lambda route: route.fulfill(json={"text": "live words"}))
    page.add_init_script(MICROPHONE)
    page.goto(f"http://127.0.0.1:{port}/#bot-editor={ACCESS_KEY}")
    get = page.locator
    box, mic, sign, stop = get("#main-input"), get("#dictate-btn"), get("#dictation-sign"), get("#dictation-stop")
    row = lambda name: get(f'.run-row[data-run-id="{name}"]')
    title = get(".run-title")
    expect(title).to_have_text("Zephyr")
    expect(mic).to_have_attribute("aria-label", "Dictate message")

    def listens():
        assert page.evaluate("window.testTrack.readyState") == "live", "the microphone was closed"
        expect(sign).to_be_visible()
        expect(sign).to_contain_text("Dictating into “Zephyr”")
        expect(stop).to_be_visible()

    row("vega").click()
    box.fill("For Vega")
    row("zephyr").click()
    box.fill("Draft")
    mic.click()
    expect(get(".live-words span").last).to_have_text("live words")
    expect(sign).to_be_hidden()

    # Another chat keeps its own text, its own button and its Escape. It sends as usual.
    row("vega").click()
    expect(title).to_have_text("Vega")
    listens()
    expect(get(".live-words")).to_have_count(0)
    expect(box).to_have_value("For Vega")
    expect(mic).to_have_attribute("aria-pressed", "false")
    page.keyboard.press("Escape")
    listens()
    mic.click()
    expect(get(".toast").last).to_contain_text("Dictation still goes into “Zephyr”")
    listens()

    # Every page, the settings and a hidden window.
    get("#tab-meetings").click()
    listens()
    get("#tab-chat").dispatch_event("click")
    page.click("#sb-mode-rooms")
    listens()
    page.click("#sb-mode-projects")
    open_settings(page)
    listens()
    page.keyboard.press("Escape")
    expect(get("#settings-page")).to_be_hidden()
    page.evaluate("""() => {
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
        document.dispatchEvent(new Event('visibilitychange'));
    }""")
    page.wait_for_timeout(300)
    listens()
    page.evaluate("delete document.hidden")

    # The sign ends it. The words wait in the chat where it began, behind its draft.
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    if title.inner_text() != "Vega":
        row("vega").click()
    recordings.clear()
    stop.click()
    expect(get(".toast").last).to_contain_text("Your dictation is in “Zephyr”")
    expect(sign).to_be_hidden()
    assert page.evaluate("window.testTrack.readyState") == "ended"
    expect(box).to_have_value("For Vega")
    get(".toast").last.get_by_role("button", name="Show").click()
    expect(title).to_have_text("Zephyr")
    expect(box).to_have_value(re.compile("^Draft( Hello Alpha)+$"))

    # More than 30 seconds: every second is heard, once, and the pieces come back in order.
    page.wait_for_timeout(200)
    box.fill("")
    recordings.clear()
    quiet.clear()
    said[:] = ["one", dict(status=503, json={"error": "busy"}), "two", "three", dict(status=400, json={"error": "No speech detected"})]
    page.evaluate("window.testTone = null")
    mic.click()
    page.wait_for_function("window.testTone?.context.currentTime > 5", timeout=15000)
    expect(mic).to_have_attribute("aria-pressed", "true")
    row("vega").click()
    row("zephyr").click()
    expect(get("#dictate-status")).to_have_text(re.compile(r"^0:0\d$"))
    length = page.evaluate("window.testTone.context.currentTime") * 15
    mic.click()
    expect(box).to_have_value("one two three", timeout=15000)
    assert all(piece <= 30 for piece in recordings), recordings
    whole = sum(recordings) - recordings[1]
    assert length - 12 < whole < length + 15, (length, recordings)
    assert quiet[0] is True and quiet[-1] is False, quiet

    # A piece that stays lost is said, and the live words fill in.
    said[:] = [dict(status=503, json={"error": "Local transcription failed."})] * 2
    box.fill("")
    mic.click()
    expect(get(".live-words span").last).to_have_text("live words")
    row("vega").click()
    stop.click()
    expect(get("#toast-host")).to_contain_text("Dingo kept the live words", timeout=8000)
    row("zephyr").click()
    expect(box).to_have_value("live words")

    # One lost piece of a long dictation: the others stay, and the live words stand in for that piece alone.
    lost = [dict(status=503, json={"error": "Local transcription failed."})] * 2
    for stops_early in (True, False):
        heard = [0]

        def counts(route):
            """Says one word for every second that it has heard."""
            if stops_early and heard[0] > 32000 * 5:
                return route.fulfill(json={"text": None})
            heard[0] += len(route.request.post_data_buffer or b"")
            route.fulfill(json={"text": " ".join(f"s{n}" for n in range(heard[0] // 32000))})

        page.route("**/api/dictation/live*", counts)
        said[:] = ["one", *lost, "three", "four", "five", "six", "seven", "eight"]
        recordings.clear()
        box.fill("Draft")
        page.evaluate("window.testTone = null")
        mic.click()
        page.wait_for_function("window.testTone?.context.currentTime > 6", timeout=15000)
        mic.click()
        expect(box).to_have_value(re.compile("^Draft one .* three four"), timeout=15000)
        middle = re.match("Draft one (.*?) three four", box.input_value())[1]
        toast = get("#toast-host .toast.error").last
        expect(toast).to_contain_text("could not be transcribed")
        if stops_early:
            assert middle == "[…]", middle
            expect(toast).to_contain_text("[…]")
        else:
            seconds = [int(word[1:]) for word in middle.split()]
            begin, end = recordings[0], recordings[0] + recordings[1]
            assert seconds == list(range(seconds[0], seconds[-1] + 1)), middle
            assert abs(seconds[0] - begin) <= 3 and abs(seconds[-1] - end) <= 3, (middle, recordings)
        if stops_early:
            # Nothing at all is transcribed: the live words are not passed off as everything that was said.
            heard[0] = 0
            said[:] = lost * 8
            box.fill("Draft")
            page.evaluate("window.testTone = null")
            mic.click()
            page.wait_for_function("window.testTone?.context.currentTime > 4", timeout=15000)
            mic.click()
            expect(box).to_have_value(re.compile(r"^Draft s0 s1 s2[s\d ]* \[…\]$"), timeout=20000)
            expect(toast).to_contain_text("Dingo kept the live words. Words are missing at […]")
        page.unroute("**/api/dictation/live*", counts)
    said.clear()
    box.fill("live words")

    # The sign leads to the chat where the words go.
    said.clear()
    row("vega").click()
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    row("zephyr").click()
    expect(sign).to_contain_text("“Vega”")
    get("#dictation-open").click()
    expect(title).to_have_text("Vega")
    expect(sign).to_be_hidden()
    row("zephyr").click()

    # The chat is deleted meanwhile. The words are not.
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    before = list(runs)
    runs[:] = [run for run in runs if run["id"] != "vega"]
    refresh(page)
    expect(row("vega")).to_have_count(0)
    stop.click()
    modal = get("#modal-box")
    expect(modal).to_contain_text("The chat you dictated into was deleted.")
    expect(modal.locator("textarea")).to_have_value(re.compile("Hello Alpha"))
    expect(box).to_have_value("live words")
    modal.get_by_role("button", name="Use in a new session").click()
    expect(box).to_have_value(re.compile("Hello Alpha"))

    # A bot without a chat has a box of its own, which is not the one of a new session.
    page.click("#sb-mode-bots")
    get("#bot-list .bot-row", has_text="Hunter").first.click()
    expect(box).to_have_value("")
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    get("#bot-list .bot-row", has_text="Watchdog").first.click()
    expect(sign).to_contain_text("“Hunter”")
    expect(box).to_have_value("")
    stop.click()
    expect(get(".toast").last).to_contain_text("“Hunter”")
    expect(box).to_have_value("")
    get("#bot-list .bot-row", has_text="Hunter").first.click()
    expect(box).to_have_value(re.compile("Hello Alpha"))
    page.click("#sb-mode-projects")
    row("zephyr").click()
    expect(box).to_have_value("live words")
    runs[:] = before
    refresh(page)
    assert not problems, problems


def check_dictation_draft(page, port):
    recordings, quiet, ready = [], [], [False]
    # While this is a list, the computer takes its time to turn the sound off.
    slow = None

    def hush(route):
        quiet.append(route.request.post_data_json["on"])
        if quiet[-1] and slow is not None:
            return slow.append(route)
        return route.fulfill(json={"quiet": quiet[-1]})

    def wait_for(done, what):
        for _ in range(100):
            if done():
                return
            page.wait_for_timeout(50)
        raise AssertionError(what)

    def voice(route):
        request = route.request
        assert request.headers.get("x-dingo-editor") == ACCESS_KEY
        if request.method == "GET":
            return route.fulfill(json={"available": True, "ready": ready[0], "can_quiet": True})
        recordings.append(request.post_data_buffer)
        return route.fulfill(json={"text": "Hello Alpha"})

    debug = []
    page.on("console", lambda m: debug.append(m.text) if m.type == "debug" else None)
    page.route("**/api/dictation", voice)
    page.route("**/api/dictation/quiet", hush)
    page.add_init_script(MICROPHONE)
    page.goto(f"http://127.0.0.1:{port}/#bot-editor={ACCESS_KEY}")
    expect(page.locator(".run-title")).to_have_text("Zephyr")
    expect(page.locator("#cmd-palette-btn kbd")).to_have_text("Ctrl K")
    box = page.locator("#main-input")
    mic = page.locator("#dictate-btn")
    status = page.locator("#dictate-status")

    # Without a language the button leads to the place where one is downloaded.
    expect(mic).to_have_attribute("aria-label", "Set up dictation")
    mic.click()
    expect(page.locator("#settings-pane-voice")).to_be_visible()
    assert page.evaluate("window.testTrack") is None, "the microphone was opened"
    page.keyboard.press("Escape")
    expect(page.locator("#settings-page")).to_be_hidden()
    # The next press finds the language that has arrived meanwhile.
    ready[0] = True

    box.fill("Draft")
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.keyboard.press("Escape")
    expect(mic).to_have_attribute("aria-pressed", "false")
    assert page.evaluate("window.testTrack.readyState") == "ended"
    expect(box).to_have_value("Draft")
    # The computer is silent exactly as long as the microphone listens.
    assert quiet == [True, False], quiet
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    mic.click()
    expect(box).to_have_value("Draft Hello Alpha")
    assert len(recordings) == 1 and 3200 <= len(recordings[0]) <= 960000
    assert quiet == [True, False] * 2, quiet

    # What is said before the computer has turned its sound off belongs to the recording.
    slow = []
    mic.click()
    wait_for(lambda: slow, "the sound was never turned off")
    page.wait_for_function("window.testTone.context.currentTime > 1")
    page.evaluate("window.testGain.value = 0.001")
    page.wait_for_timeout(200)
    slow.pop().fulfill(json={"quiet": True})
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_timeout(300)
    mic.click()
    expect(box).to_have_value("Draft Hello Alpha Hello Alpha")
    loud = sum(abs(sample) > 3000 for sample in array("h", recordings.pop())) / 16000
    assert loud > 0.7, f"only {loud:.2f} s of the first second was recorded"
    assert quiet == [True, False] * 3, quiet

    # A cancel while the sound is being turned off: the microphone is free at once, and the
    # sound comes on again after that, also when the next recording has already begun.
    quiet.clear()
    mic.click()
    wait_for(lambda: slow, "the sound was never turned off")
    expect(mic).to_have_attribute("aria-pressed", "true")
    page.keyboard.press("Escape")
    expect(mic).to_have_attribute("aria-pressed", "false")
    assert page.evaluate("window.testTrack.readyState") == "ended"
    mic.click()
    expect(mic).to_have_attribute("aria-pressed", "true")
    assert quiet == [True], quiet
    slow.pop().fulfill(json={"quiet": True})
    wait_for(lambda: slow, "the second recording did not turn the sound off")
    assert quiet == [True, False, True], quiet
    page.keyboard.press("Escape")
    slow.pop().fulfill(json={"quiet": True})
    wait_for(lambda: len(quiet) == 4, "the sound stayed off after a cancel")
    assert quiet == [True, False] * 2, quiet
    slow = None

    # A permission that arrives after the cancel does not leave the microphone open.
    page.evaluate("""() => {
        const open = window.realOpen = navigator.mediaDevices.getUserMedia;
        navigator.mediaDevices.getUserMedia = () => new Promise(done => { window.allow = async () => done(await open()); });
    }""")
    mic.click()
    expect(status).to_have_text("Waiting…")
    page.keyboard.press("Escape")
    page.evaluate("window.allow()")
    page.wait_for_function("window.testTrack.readyState === 'ended'")
    page.evaluate("navigator.mediaDevices.getUserMedia = window.realOpen")
    assert quiet == [True, False] * 2, "the sound was turned off for a cancelled recording"

    # The microphone is open but sends pure silence: the counter must not run yet.
    page.evaluate("window.testVolume = 0")
    page.evaluate("window.testTone = null")
    mic.click()
    page.wait_for_function("window.testTone?.context.currentTime > 0.6")
    expect(status).to_have_text("Waiting…")
    expect(mic).to_have_attribute("aria-pressed", "false")
    expect(mic).to_have_attribute("aria-label", "Cancel, waiting for microphone")
    expect(status).to_have_text("Can’t hear you")
    page.evaluate("window.testGain.value = 1")
    expect(mic).to_have_attribute("aria-pressed", "true")
    expect(mic).to_have_attribute("aria-label", "Stop dictation")
    expect(status).to_have_text("0:00")
    page.wait_for_timeout(500)
    mic.click()
    expect(box).to_have_value("Draft" + " Hello Alpha" * 3)
    loud = sum(abs(sample) > 3000 for sample in array("h", recordings.pop())) / 16000
    assert loud > 0.3, f"only {loud:.2f} s was recorded after the silence"

    # A microphone that goes away without a sound says so.
    page.evaluate("window.testTone = null")
    mic.click()
    page.wait_for_function("window.testTone?.context.currentTime > 1")
    expect(status).to_have_text("Waiting…")
    page.evaluate("window.testTrack.dispatchEvent(new Event('ended'))")
    expect(page.locator("#toast-host")).to_contain_text("The microphone sent no sound.")
    expect(status).to_be_hidden()
    page.evaluate("window.testVolume = 1")
    wait_for(lambda: len(quiet) == 8, "the sound stayed off")
    assert quiet == [True, False] * 4, quiet
    page.evaluate("localStorage.setItem('dingo.dictation.quiet', '0')")
    turned_off = list(quiet)
    box.fill("Draft Hello Alpha")

    # Where the time went is readable in the console, and in Settings for the app, which has none.
    assert "First samples: " in debug[-1] and "First sound: " not in debug[-1], debug[-1]
    timed = next(text for text in reversed(debug) if "First sound: " in text)
    for step in ("Microphone: ", "Click: 0 ms", "Worklet ready: ", "Microphone open: ", "First samples: "):
        assert step in timed, timed
    open_settings(page)
    page.click("#settings-nav-voice")
    expect(page.locator("#settings-voice-host")).to_contain_text("Mute this computer while I dictate")
    page.click("#dictation-times summary")
    expect(page.locator("#dictation-times")).to_contain_text("Microphone open: ")
    page.keyboard.press("Escape")
    expect(page.locator("#settings-page")).to_be_hidden()
    check_live_words(page, "Draft Hello Alpha", box, mic)
    page.evaluate("localStorage.setItem('dingo.dictation.quiet', '0')")
    assert page.evaluate("window.testTrack.readyState") == "ended"

    # A permission question that nobody answers must not lock the button.
    page.evaluate("""() => {
        window.answered = navigator.mediaDevices.getUserMedia;
        navigator.mediaDevices.getUserMedia = () => new Promise(() => {});
    }""")
    mic.click()
    expect(page.locator("#dictate-status")).to_have_text("Waiting…")
    expect(mic).to_be_enabled()
    mic.click()
    expect(page.locator("#dictate-status")).to_be_hidden()
    expect(mic).to_have_attribute("aria-label", "Dictate message")

    # Without a microphone the page says so. The second name comes from the web view on Linux.
    for name in ("NotFoundError", "OverconstrainedError"):
        page.evaluate("""(name) => {
            navigator.mediaDevices.getUserMedia = () => Promise.reject(new DOMException('', name));
        }""", name)
        mic.click()
        toast = page.locator(".toast", has_text="No microphone is connected.")
        expect(toast).to_be_visible()
        expect(mic).to_have_attribute("aria-label", "Dictate message")
        page.evaluate("document.querySelectorAll('.toast').forEach((toast) => toast.remove())")
    page.evaluate("navigator.mediaDevices.getUserMedia = window.answered")

    # Dictation also works inside Rooms composer without auto-sending.
    room = {
        "id": "r-voice",
        "name": "Voice Room",
        "project": None,
        "members": {"alpha": "Alpha", "hunter": "Hunter"},
        "participants": ["alpha", "hunter"],
        "status": "idle",
        "turn": 0,
        "queue": [],
        "proposal": None,
        "approvals": [],
        "objections": {},
        "error": None,
        "notes": [],
        "messages": [],
        "revision": 1,
    }
    page.route(
        "**/api/rooms*",
        lambda route: route.fulfill(
            json={
                "rooms": [
                    {"id": room["id"], "name": room["name"], "status": "idle", "members": room["members"]}
                ],
                "room": room,
            }
        ),
    )
    page.click("#sb-mode-rooms")
    room_box = page.locator("#room-text")
    room_mic = page.locator("#room-dictate-btn")
    expect(room_mic).to_be_visible()
    room_box.fill("@hunter")
    room_mic.click()
    expect(room_mic).to_have_attribute("aria-pressed", "true")
    page.keyboard.press("Escape")
    expect(room_mic).to_have_attribute("aria-pressed", "false")
    expect(room_box).to_have_value("@hunter")
    room_mic.click()
    expect(room_mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    room_mic.click()
    expect(room_box).to_have_value("@hunter Hello @alpha")
    assert len(recordings) == 2 and 3200 <= len(recordings[1]) <= 960000
    assert quiet == turned_off, "switched off in Settings"
    assert page.evaluate("window.testTrack.readyState") == "ended"
    check_live_words(page, "", room_box, room_mic)
    # Verify spoken Turkish/English voice addressing without typing '@'
    page.unroute("**/api/dictation")
    page.route(
        "**/api/dictation",
        lambda route: route.fulfill(
            json=(
                {"available": True, "ready": True}
                if route.request.method == "GET"
                else {"text": "Merhaba Alfa, et hunter'a sor bakalım"}
            )
        ),
    )
    room_box.fill("")
    room_mic.click()
    expect(room_mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    room_mic.click()
    expect(room_box).to_have_value("Merhaba @alpha, @hunter'a sor bakalım")
    page.unroute("**/api/dictation")
    page.route(
        "**/api/dictation",
        lambda route: route.fulfill(
            json=(
                {"available": True, "ready": True}
                if route.request.method == "GET"
                else {"text": "Herkes baksın şuna"}
            )
        ),
    )
    room_box.fill("")
    room_mic.click()
    expect(room_mic).to_have_attribute("aria-pressed", "true")
    page.wait_for_function("window.testTone.context.currentTime > 0.6")
    room_mic.click()
    expect(room_box).to_have_value("@everyone baksın şuna")


def check_pack_menu(page):
    """One table for provider, model and effort. Every cell opens its own list."""
    get = page.locator
    page.click("#pick-pack")
    table = get(".pop .pack-table")
    expect(table.locator(".pack-bot strong")).to_have_text(["Alpha", "Hunter", "Watchdog", "Scout"])
    check_visible_role_names(page)
    hunter = table.locator('[data-pack-role="hunter"]')
    # The provider cell lists providers, not models.
    hunter.locator('[data-cell="provider"]').click()
    expect(get(".pop [data-provider]")).to_have_count(6)
    expect(get(".pop [data-model]")).to_have_count(0)
    expect(get('.pop [data-provider="anthropic"]')).to_contain_text("Connect")
    page.click('.pop [data-provider="opencode"]')
    expect(hunter.locator('[data-cell="provider"]')).to_contain_text("OpenCode")
    saved = last_post("/api/settings")[1]
    assert saved["role_model"] == {"role": "hunter", "provider": "opencode", "model": None}, saved
    assert "run_id" not in saved, saved
    # The model cell stays inside that provider.
    hunter.locator('[data-cell="model"]').click()
    expect(get(".pop [data-model]")).to_have_count(2)
    page.click('.pop [data-model="opencode-go/gpt-6-luna"]')
    expect(hunter.locator('[data-cell="model"]')).to_contain_text("gpt-6-luna")
    # The lead's row belongs to this session, like the pickers in the message box.
    table.locator('[data-pack-role="alpha"] [data-cell="effort"]').click()
    expect(get(".pop [data-effort]")).to_have_count(4)
    expect(get('.pop [data-effort="medium"]')).to_contain_text("model default")
    page.click('.pop [data-effort="low"]')
    saved = last_post("/api/settings")[1]
    assert saved["run_id"] == "zephyr" and saved["effort"] == "low", saved
    page.keyboard.press("Escape")
    expect(get(".pop:not(.bye)")).to_have_count(0)
    expect(get("#pick-effort")).to_contain_text("Low")
    # An id the catalog does not know is still usable.
    page.click("#pick-model")
    page.keyboard.type("next-model")
    page.keyboard.press("Enter")
    expect(get("#pick-model")).to_contain_text("next-model")
    assert last_post("/api/settings")[1]["role_model"]["model"] == "next-model"
    posts.clear()


def check_claude_steps(page):
    """A result ends its own step, a long row stays inside the chat, and a refusal is one step."""
    get = page.locator
    run = session("Vega-2", "Check the queue", "running")
    saved_events = list(events)
    at = NOW - 60000

    def put(kind, ms, role="alpha", **fields):
        events.append(dict(seq=len(events) + 1, role=role, event=dict(type=kind, **fields), created_at_ms=at + ms))

    runs.append(run)
    events.clear()
    # Sessions up to 0.2.0 stored the ID of the call as the name of the result.
    put("tool_call", 1000, name="Read", input=dict(file_path="/work/dingo/src/a.rs"))
    put("tool_call", 1100, name="Grep", input=dict(pattern="queue"))
    put("tool_result", 1500, name="toolu_01WPXRBJBJRpWS6UU7FfJLnR", output="ok", is_error=False)
    put("tool_result", 1600, name="toolu_01SdA2usEMU1ZCavvGPTZixp", output="ok", is_error=False)
    put("text_delta", 2000, text="I read the queue.")
    # This turn was cut off in the middle of a step.
    put("tool_call", 3000, name="Read", input=dict(file_path="/work/dingo/src/cut.rs"))
    put("completed", 3100, summary="")
    put("text_delta", 3200, role="user", text="Go on")
    put("started", 3300, cli="claude", model="")
    long_name = "mcp__plane__" + "retrieve_workitem_with_every_relation_" * 5
    put("tool_call", 4000, name=long_name, input={})
    put("tool_result", 4100, name=long_name, output="ok", is_error=False)
    put("tool_call", 4200, name="Bash", input=dict(command="cat /etc/sudoers"))
    put("tool_result", 4300, name="toolu_01TtEVn36A8r2ZhUoGepHN45", output="cat: /etc/sudoers: Permission denied", is_error=True)
    # A helper of the CLI itself is a step like any other, with what it was for.
    put("tool_call", 4400, name="Agent", input=dict(subagent_type="web-fetch", description="Check the key parsing", prompt="Fetch the page"))
    put("tool_result", 4500, name="Agent", output="Found it.", is_error=False)
    put("text_delta", 5000, text="That file is closed, so I went on without it.")
    try:
        page.set_viewport_size(SMALLEST_WINDOW)
        page.reload()
        timeline = get("#timeline")
        expect(timeline).to_contain_text("went on without it")
        # The suggested skill lies over the end of the chat at this size.
        page.add_style_tag(content="#skill-candidate-card { display: none !important; }")
        expect(timeline).not_to_contain_text("toolu_")
        work = get("#timeline .activity")
        expect(work.first.locator(".lbl").first).to_have_text("Explored 1 file, 1 search")
        expect(get("#timeline :is(.activity, .step) > .row-head > .spin")).to_have_count(0)
        assert get("#chat-scroll").evaluate("n => n.scrollWidth <= n.clientWidth"), "a long row widens the chat"
        expect(work.last.locator(".lbl").first).to_contain_text("asked 1 helper")
        press(work.last.locator(".row-head").first)
        helper = work.last.locator('[data-tool="Agent"]')
        expect(helper).to_contain_text("Asked a helper")
        expect(helper).to_contain_text("Check the key parsing")
        press(work.last.locator(".row-head").first)
        expect(get("#timeline .agent-notice")).to_have_count(0)
        # The run went on, so there is no error card. The step says what happened.
        expect(get("#timeline .err-card")).to_have_count(0)
        last = work.last
        expect(last.locator(".end").first).to_have_text("1 error")
        # The buttons of the message below take the place of the count.
        # WebKit does not draw the row again when `:has(+ … :hover)` starts to match; there the buttons cover the count.
        get("#timeline .msg-assistant").last.hover()
        if engine == "chromium":
            expect(last.locator(".end").first).to_be_hidden()
        page.mouse.move(0, 0)
        expect(last.locator(".end").first).to_be_visible()
        last.locator(".row-head").first.click()
        refused = last.locator(".step.err")
        expect(refused).to_contain_text("Refused")
        refused.locator(".row-head").click()
        expect(refused).to_contain_text("Access was refused.")
        expect(refused.locator(".io-pre.out")).to_contain_text("Permission denied")
    finally:
        runs.remove(run)
        events[:] = saved_events
        page.set_viewport_size({"width": 1440, "height": 900})
        page.reload()


def check_run_end(page):
    """A run that broke off says why in one sentence. What else is known is under Diagnostics."""
    get = page.locator
    saved_events, card = list(events), get("#timeline .err-card")
    run = session("Sirius-2", "Tidy the release notes", "failed")
    end = dict(at_ms=NOW - 60000, exit_code=None, signal=None, last_error=None,
               stopped_by="daemon_shutdown", reason="Dingo closed while it was working.")
    run["end"] = end

    def show(error=None, status="failed", **fields):
        end.update(fields)
        run["status"] = status
        events[:] = [
            dict(seq=1, role="alpha", event=dict(type="started", cli="claude", model=""), created_at_ms=NOW - 90000),
            dict(seq=2, role="alpha", event=dict(type="text_delta", text="I am reading the notes."), created_at_ms=NOW - 80000),
        ]
        if error:
            events.append(dict(seq=3, role="alpha", event=dict(type="failed", message=error), created_at_ms=NOW - 60000))
        page.reload()
        get("#run-list .run-row[data-run-id='sirius-2']").click()
        expect(get("#timeline")).to_contain_text("reading the notes")

    runs.append(run)
    try:
        # Nothing in the conversation tells that Dingo went away.
        show()
        expect(card).to_have_count(1)
        expect(card.locator(".err-title")).to_have_text("Dingo closed while it was working.")
        # The program has a text of its own, which nobody has to read first.
        show("'claude' exited with status None: panic", stopped_by="unknown", signal=9, last_error="panic",
             reason="The agent’s program was ended from outside. It is not known by whom.")
        expect(card).to_have_count(1)
        expect(card.locator(".err-title")).to_have_text("The agent’s program was ended from outside. It is not known by whom.")
        expect(card.locator(".err-raw")).to_be_hidden()
        card.locator("summary").click()
        for known in ("exited with status None", "Stopped by: not known", "Signal: 9", "Last error: panic"):
            expect(card.locator(".err-raw")).to_contain_text(known)
        expect(card.locator(".err-raw")).not_to_contain_text("Exit code")
        # An advice says more than the text of the error.
        show("HTTP 429", signal=None, last_error="HTTP 429", reason="HTTP 429")
        expect(card.locator(".err-title")).to_contain_text("Request limit reached")
        # A limit is no error either: Dingo goes on by itself, and the user can stop that.
        run["end"], run["waits_until_ms"] = None, int(datetime(2099, 1, 5, 15, 0).timestamp() * 1000)
        show("You've hit your session limit", status="waiting")
        expect(card).to_have_count(0)
        notice = get("#timeline .agent-notice")
        expect(notice.locator("strong")).to_contain_text("Waiting until")
        expect(notice).to_contain_text("goes on by itself")
        expect(get("#run-list .run-row[data-run-id='sirius-2']")).to_contain_text("Until")
        with page.expect_request(lambda r: r.url.endswith("/api/runs/sirius-2/cancel")):
            notice.get_by_role("button", name="Stop waiting").click()
        run["waits_until_ms"] = NOW - 1000
        show(status="waiting")
        expect(notice.locator("strong")).to_have_text("Goes on in a moment")
        run["end"], run["waits_until_ms"] = end, None
        # A stop is no error.
        show(status="cancelled", stopped_by="alpha", last_error=None, reason="Alpha stopped it.")
        expect(card).to_have_count(0)
        expect(get("#timeline .tl-meta")).to_have_text("Alpha stopped it.")
    finally:
        runs.remove(run)
        events[:] = saved_events
        page.reload()


def check_thinking_and_titles(page):
    """Thinking streams, folds to one line, and says so when a provider keeps it private."""
    get = page.locator
    run = session("Rift-3", "[SOUL: Bold (bold)]\nBe bold.\n[/SOUL]\n\nRefresh expired sessions once", "running")
    run["generated_name"] = True
    helper = session("Lyra-9", "Find the 401 handler", "running", "rift-3")
    helper.update(role="scout", created_at_ms=NOW - 54500)
    saved_events = list(events)
    at = NOW - 60000

    def put(kind, ms, role="alpha", **fields):
        events.append(dict(seq=len(events) + 1, role=role, event=dict(type=kind, **fields), created_at_ms=at + ms))

    runs.append(run)
    events.clear()
    put("thinking", 4000, text="**Tracing the refresh path**\n\nThe session is read from many places.")
    try:
        page.reload()
        # A generated name gives way to the task; the persona wrapper never shows.
        expect(get(".run-title")).to_have_text("Refresh expired sessions once")
        live = get("#timeline .thinking.live")
        expect(live).to_contain_text("read from many places")
        runs.append(helper)
        put("text_delta", 5000, text="I will share one promise.")
        put("tool_call", 6000, name="read", input=dict(path="/work/dingo/src/a.rs"))
        put("tool_result", 6500, name="read", output="ok")
        put("tool_call", 7000, name="edit", input=dict(path="/work/dingo/src/a.rs", oldString="a\nb", newString="a\nc\nd"))
        put("tool_result", 7500, name="edit", output="ok")
        put("tool_call", 7600, name="execute", input=dict(code='const r = await tools.dingo_session.read_subagent({}); return r'))
        put("tool_result", 7700, name="execute", output="{}")
        put("tool_call", 7800, name="execute", input=dict(code='const r = await tools.plane.workitem({action: "list"}); return r'))
        put("tool_result", 7900, name="execute", output="{}")
        put("thinking", 9000, text="")
        put("text_delta", 9500, role="system", text="[subagent notification] Lyra-9 (0a1b2c3d) finished with status completed.\nRun: x\nRole: Scout\nSummary: Found it.\nReview its result with read_subagent")
        put("text_delta", 10000, text="Done.")
        refresh(page)
        expect(get("#timeline .thinking.live")).to_have_count(0)
        done = get("#timeline .thinking").first
        expect(done).to_contain_text("Thought for")
        expect(done).to_contain_text("Tracing the refresh path")
        expect(done.locator(".fold")).to_have_js_property("inert", True)
        done.locator(".row-head").click()
        expect(done.locator(".think")).to_contain_text("read from many places")
        # Steps between two messages are one line that says what happened.
        work = get("#timeline .activity")
        expect(work).to_contain_text("Explored 1 file, edited a.rs, used plane workitem")
        expect(work.locator(".end")).to_have_text("+2 −1")
        expect(get("#timeline .thinking").last).to_contain_text("does not share the text")
        note = get("#timeline .note")
        expect(note).to_contain_text("Lyra-9 finished")
        expect(note).not_to_contain_text("read_subagent")
        # What Dingo writes for the agent stays out, and a warning is a sentence.
        put("completed", 10100, role="system", summary="[workdir changed: /a -> /b; earlier turns compacted, fresh session]")
        put("text_delta", 10200, role="system", text="[warning] the file changes of this turn cannot be undone: it went on in another directory")
        refresh(page)
        expect(note.last).to_contain_text("The agent went on in another folder.")
        expect(get("#timeline")).not_to_contain_text("workdir changed")
        # The lead ended its turn, its agent still works: that is not done yet.
        sign = get(f'.run-row [data-run-state="{run["id"]}"]')
        before = run["status"], helper["status"]
        run["status"], helper["status"] = "completed", "running"
        refresh(page)
        expect(sign).to_have_text("Waiting")
        helper["status"] = "completed"
        refresh(page)
        expect(sign).not_to_have_text("Waiting")
        run["status"], helper["status"] = before
        refresh(page)
        crew = get("#timeline .crew-row")
        expect(crew).to_contain_text("Find the 401 handler")
        crew.click()
        expect(get("#subagent-chat-head")).to_contain_text("Lyra-9")
        page.click("#close-right-btn")
        # The steps of a workflow are one card, which says how far it is. So does a step itself.
        seat = dict(id="wf-1", name="council", status="running", step="vote_a", steps=7, done=0)
        helper["workflow"] = seat
        helper["status"] = "running"
        refresh(page)
        card = get("#timeline .delegation.workflow")
        expect(card.locator(".lbl").first).to_have_text("Workflow council, 0 of 7 steps done")
        expect(card.locator(".crew-row")).to_contain_text("step vote a, ")
        card.locator(".crew-row").click()
        expect(get("#subagent-timeline .tl-meta").first).to_have_text("Step “vote a” of the council workflow")
        page.click("#close-right-btn")
        # The map opens on this workflow, though a newer one runs and other agents work.
        def flow(key, name, step, at):
            return dict(id=key, workflow_name=name, task="", status="running", created_at_ms=at, finished_at_ms=None,
                        steps=[dict(step_id=step, role="scout", depends_on=[], wave=0, ord=0, status="running", run_id=None,
                                    queued_at_ms=at, started_at_ms=at, finished_at_ms=None, wait_ms=0, run_ms=1000, error=None)])
        flows = [flow("wf-2", "review-panel", "security", NOW), flow("wf-1", "council", "vote_a", NOW - 9000)]
        flow_url = f'**/api/runs/{run["id"]}/workflow'
        page.route(flow_url, lambda r: r.fulfill(json=dict(workflow=flows[0], workflows=flows)))
        card.get_by_role("button", name="Show on the map").click()
        expect(get("#tab-map")).to_have_attribute("aria-selected", "true")
        expect(get("#map-source-workflow")).to_have_attribute("aria-pressed", "true")
        expect(get('.map-node[data-wf-step="vote_a"]')).to_be_visible()
        expect(get("#map-workflow-select")).to_have_value("wf-1")
        expect(get("#map-workflow-select option")).to_have_count(2)
        page.unroute(flow_url)
        page.click("#tab-chat")
        helper["status"] = "completed"
        helper["workflow"] = dict(seat, status="completed", done=5)
        refresh(page)
        expect(card.locator(".lbl").first).to_have_text("Workflow council finished, 5 of 7 steps")
        helper["workflow"] = dict(seat, status="completed", done=7)
        refresh(page)
        expect(card.locator(".lbl").first).to_have_text("Workflow council finished, 7 steps")
        put("text_delta", 10300, role="system", text="[workflow notification] Workflow council (0a1b-2c): completed.\n- a (Scout): completed, run x\n\nResult of synthesis:\nTake the second plan.\n\nContinue the task with this result. read_run_logs shows what a step did.")
        refresh(page)
        expect(note.last).to_contain_text("Workflow council finished")
        expect(note.last).to_contain_text("Take the second plan.")
        expect(note.last).not_to_contain_text("read_run_logs")
        del helper["workflow"]
        helper["status"] = before[1]
        refresh(page)
        # Stopping the lead leaves its agent working, and the button says exactly that.
        run["status"] = "cancelled"
        refresh(page)
        expect(get("#main-stop-btn")).to_contain_text("Stop Lyra-9")
        with page.expect_request(lambda q: q.url.endswith("/api/runs/lyra-9/cancel")):
            page.click("#main-stop-btn")
        expect(get("#main-stop-btn")).to_contain_text("Stopping")
        # An agent that waits for a limit would start by itself, so Stop reaches it through its lead.
        helper.update(status="waiting", waits_until_ms=NOW + 3600000)
        for status in ("cancelled", "completed", "running", "waiting"):
            run["status"] = status
            page.reload()
            stop = get("#main-stop-btn")
            expect(stop).to_be_visible()
            if status in ("cancelled", "completed"):
                expect(stop).to_contain_text("Stop Lyra-9")
                assert "waits and goes on" in stop.get_attribute("title")
            with page.expect_request(lambda q: q.url.endswith("/api/runs/rift-3/cancel")):
                stop.click()
        run["status"], helper["status"] = "completed", "cancelled"
        refresh(page)
        expect(get("#main-stop-btn")).to_be_hidden()
    finally:
        runs.clear()
        events[:] = saved_events
        posts.clear()


def test_workspace():
    with sync_playwright() as playwright:
        browser = launch(playwright)
        check_access_key(browser)
        # The pretend microphone of this check is not heard in headless WebKit.
        if engine == "chromium":
            check_dictation(browser)
        check_routines(browser)
        page = browser.new_page(viewport={"width": 1440, "height": 900})
        page.set_default_timeout(4000)
        keep_errors(page, errors, ("error", "warning"))
        page.route("**/*", respond)
        page.goto(PRIVATE_LINK)
        get = page.locator
        expect(get(".run-title")).to_have_text("Zephyr")
        # The side panel stays closed until somebody asks for it.
        expect(get("#right-pane")).to_be_hidden()
        page.click("#toggle-right-btn")
        page.click("#panel-tab-details")
        expect(get(".file-link")).to_have_count(2)
        page.click("#close-right-btn")
        expect(get("#right-pane")).to_be_hidden()
        # The board belongs to the open session, so it sits next to Chat and not in the sidebar.
        expect(get("#sidebar #tab-board")).to_have_count(0)
        page.click("#session-tabs #tab-board")
        expect(get("#tab-board")).to_have_attribute("aria-selected", "true")
        expect(get(".run-title")).to_be_visible()
        expect(get("#board-feed")).to_contain_text("<b>review</b>")
        expect(get("#board-feed b")).to_have_count(0)
        expect(get("#board-feed .accepted")).to_have_text("accepted")
        get("#board-note").fill("Hello team")
        with page.expect_request(lambda r: r.method == "POST" and "/api/board?" in r.url):
            page.click("#board-submit")
        expect(get("#board-note")).to_have_value("")
        to_chat(page)
        check_maintenance_scope(page)
        check_room(page)
        check_decisions(page)
        check_files(page)
        check_past_decisions(page)
        check_palettes(page)
        check_load(page)
        check_skill_usage(page)
        check_features(page)
        check_visible_role_names(page)
        check_agent_faces(page)
        check_bots_and_simple_mode(page)
        check_danger_modal(page)
        check_merge_queue_scroll(page)
        # The strip under the message box: spend, context, and the tightest limit.
        strip = get("#usage-summary")
        expect(strip).to_contain_text("19.7k tokens · $1.42")
        expect(strip).to_contain_text("Context 20%")
        strip.click()
        expect(get(".pop")).to_contain_text("54.4k of 272k")
        expect(get(".pop")).to_contain_text("18% left")
        expect(get(".pop")).to_contain_text("OpenCode Go, month43% left")
        page.keyboard.press("Escape")
        # Quota & Usage section surfaces per-provider remaining % and local token usage.
        open_settings(page)
        expect(get("#settings-page")).to_be_visible()
        page.click("#quota-btn")
        expect(get("#settings-pane-quota")).to_be_visible()
        expect(get("#settings-page")).to_contain_text("18% left")
        page.keyboard.press("Escape")
        expect(get("#settings-page")).to_be_hidden()
        # Left Backlog rail supports multi-select into composer; right Floating Todo tracks update_steps.
        page.set_viewport_size({"width": 1820, "height": 900})
        expect(get("#backlog-rail")).to_be_visible()
        expect(get("#backlog-rail")).to_contain_text("Cost Dashboard")
        expect(get("#floating-todo")).to_be_visible()
        expect(get("#floating-todo")).to_contain_text("Build Quota modal")
        expect(get("#floating-todo")).to_contain_text("1/3")
        check_chat_restore(page)
        check_session_switch_race(page)
        check_sent_message(page)
        check_delete_session(page)
        get("#backlog-rail .rail-item").nth(0).click()
        expect(get("#main-input")).to_have_value("Apply backlog item: Cost Dashboard")
        get("#backlog-rail .rail-item").nth(1).click()
        expect(get("#main-input")).to_have_value("Apply backlog items:\n- Cost Dashboard\n- Command Palette")
        get("#backlog-rail .rail-toggle").filter(has_text="Clear").click()
        expect(get("#main-input")).to_have_value("")
        page.set_viewport_size({"width": 1440, "height": 900})
        # Stop is its own button; Send appears next to it once there is text to queue.
        stop, send = get("#main-stop-btn"), get("#main-send-btn")
        expect(stop).to_be_visible()
        expect(stop).to_have_text("")
        expect(stop).to_have_attribute("aria-label", "Stop Alpha")
        assert stop.bounding_box()["width"] == stop.bounding_box()["height"]
        # The time of the whole turn stands once, next to the last thing that moves.
        time = get("#timeline .turn-time")
        expect(time).to_have_count(1)
        expect(time).to_have_text(re.compile(r"^(\d+[hms] ?)+$"))
        assert page.evaluate("""() => {
          const spinning = [...document.querySelectorAll('#timeline .row-head > .spin')];
          return spinning[spinning.length - 1].parentNode.contains(document.querySelector('#timeline .turn-time'));
        }""")
        expect(send).to_be_hidden()
        get("#main-input").fill("next step")
        expect(send).to_be_visible()
        expect(send).to_have_attribute("data-mode", "queue")
        expect(send).to_have_attribute("aria-label", "Queue message")
        expect(stop).to_be_visible()
        # Esc never stops a run while there is a draft to lose.
        page.press("#main-input", "Escape")
        assert not [p for p in posts if p[0].endswith("/cancel")], posts
        get("#main-input").fill("")
        expect(send).to_be_hidden()
        # Quoted text inside user bubbles renders as a distinct blockquote, and interrupted renders compactly.
        expect(get("#timeline .msg-user blockquote.msg-quote")).to_have_text("Quoted summary line")
        expect(get("#timeline .tl-meta.tl-interrupted")).to_contain_text("Interrupted")
        expect(get("#timeline .err-card")).to_have_count(0)
        # While daemon is compacting context, the live wait indicator surfaces the reason.
        events.append(dict(
            seq=len(events) + 1,
            role="system",
            event=dict(type="completed", summary="[compacting context at 160000/200000 tokens]"),
            created_at_ms=NOW,
        ))
        refresh(page)
        expect(get("#timeline .tl-compacting")).to_contain_text("Compacting context")
        events.pop()
        refresh(page)
        check_workflow(page)
        check_workflow_preflight_and_retry(page)
        check_workflow_retry_session_switch(browser)
        check_approval_badge(page)
        check_quotes(page)
        # A hyphenated name links only itself; a shorter agent name must not leak in.
        hyphen = get("#timeline .msg").filter(has_text="Aegis-2 finished the audit")
        expect(hyphen.locator(".agent-ref")).to_have_text(["Aegis-2"])
        # Turkish possessive suffix and an exact mention each link their own agent.
        suffix = get("#timeline .msg").filter(has_text="Aegis'in notu hazır")
        expect(suffix.locator(".agent-ref")).to_have_text(["Aegis", "Terra"])
        expect(suffix).to_contain_text("Aegis'in notu hazır: Terra tekrar denemeli.")
        page.keyboard.press("Control+k")
        page.fill("#modal-box input", "daemon restarts")
        page.press("#modal-box input", "Enter")
        expect(get("#timeline .msg:focus")).to_contain_text("daemon restarts")
        # Pressing ArrowDown while reading a focused message must not switch sessions.
        page.keyboard.press("ArrowDown")
        expect(get(".run-title")).to_have_text("Zephyr")
        assert not patches
        # The open session carries its agents in the list, and one click opens them beside it.
        expect(get(".run-group.on .run-row.child")).to_have_count(5)
        # A click on the open session hides its agents, the next one shows them again.
        open_row = get('.run-row[data-run-id="zephyr"] .run-name')
        for agents_shown in (0, 5):
            open_row.click()
            expect(get(".run-group.on .run-row.child")).to_have_count(agents_shown)
            expect(get(".run-title")).to_have_text("Zephyr")
            page.wait_for_timeout(600)
        # A double click opens another session and leaves its agents shown.
        get('.run-row[data-run-id="vega"]').click()
        expect(get(".run-title")).to_have_text("Vega")
        open_row.dblclick()
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get(".run-group.on .run-row.child")).to_have_count(5)
        suffix.locator(".agent-ref").first.click()
        expect(get("#subagent-chat-head")).to_contain_text("Aegis")
        expect(get(".run-title")).to_have_text("Zephyr")
        # The panel lists the agents of the session itself and opens one without leaving the chat.
        get("#subagent-chat-head").get_by_role("button", name="All agents").click()
        agents = get("#panel-agents .crew-row")
        expect(agents).to_have_count(5)
        expect(agents.filter(has_text="Aegis").first).to_be_focused()
        expect(get("#subagent-input")).to_be_hidden()
        agents.filter(has_text="Terra").click()
        expect(get("#subagent-chat-head")).to_contain_text("Terra")
        expect(get("#panel-agents")).to_be_hidden()
        expect(get(".run-title")).to_have_text("Zephyr")
        page.click("#close-right-btn")
        expect(get("#conn-hash")).to_have_text("629a8a8")
        # Inline backticks must not break real fenced code blocks; file links render cleanly.
        expect(get("#timeline .code-block")).to_have_count(1)
        expect(get("#timeline .code-block .code-lang")).to_have_text("bash")
        expect(get("#timeline .code-block code")).to_have_text("echo ok")
        expect(get("#timeline .file-ref")).to_have_text("web.rs")
        # Pasted/sent image reference renders as compact Image 1 chip with lightbox preview.
        expect(get("#timeline .img-chip")).to_have_text("Image 1")
        get("#timeline .img-chip").click()
        expect(get("#modal-box .img-preview-full")).to_be_visible()
        page.keyboard.press("Escape")
        expect(get("#modal-box")).to_be_hidden()
        expect(get(".reuse-text")).to_have_count(0)
        check_image_attachments(page)
        # WebKit cannot load a blob: picture while Playwright answers the requests. The app itself can.
        if engine == "chromium":
            check_image_memory(browser)
        # @file autocomplete lists project files and inserts @path.
        get("#main-input").fill("@hooks")
        expect(get("#slash-popup")).to_be_visible()
        expect(get("#slash-popup .slash-item").first).to_contain_text("@crates/dingo-core/src/hooks.rs")
        get("#main-input").press("Enter")
        expect(get("#main-input")).to_have_value("@crates/dingo-core/src/hooks.rs ")
        # Shift+Tab toggles read-only Plan mode.
        get("#main-input").press("Shift+Tab")
        expect(get("#composer-plan-mode")).to_be_checked()
        get("#main-input").press("Shift+Tab")
        expect(get("#composer-plan-mode")).not_to_be_checked()
        # Natural-language trigger surfaces the Soul pill transparently and lets the user dismiss it.
        get("#main-input").fill("Bu sorunu derinlemesine araştır")
        expect(get('#composer-soul-bar .soul-pill[data-soul="deepdiver"]')).to_be_visible()
        get("#composer-soul-bar .soul-pill-dismiss").click()
        expect(get("#composer-soul-bar")).to_be_hidden()
        get("#main-input").fill("")
        page.click("#tab-map")
        # A small pack shows everyone; folding is a choice.
        expect(get("#map-hide-failed-btn")).to_have_text("Hide failed")
        get("#map-hide-failed-btn").click()
        expect(get("#map-hide-failed-btn")).to_have_text("Show failed")
        get("#map-hide-failed-btn").click()
        expect(get("#map-nodes .wf-wave-lane")).to_have_count(3)
        expect(get('.wf-wave-lane[data-wf-wave="2"] .wf-wave-head')).to_contain_text("2 parallel")
        expect(get("#map-nodes .scent-territory")).to_have_count(2)
        expect(get('.map-node[data-wf-step="audit_a"] .scent-role')).to_have_text("Watchdog")
        expect(get('.map-node[data-wf-step="plan"] .scent-role')).to_have_text("Scout")
        expect(get('.map-node[data-wf-step="merge"] .scent-role')).to_have_text("Hunter")
        expect(get("#map-nodes")).not_to_contain_text("ORCHESTRATOR")
        expect(get("#map-nodes .map-node[data-wf-step]")).to_have_count(4)
        expect(get("#map-edges path[data-from][data-to]")).to_have_count(4)
        expect(get('.map-node[data-wf-step="merge"]')).to_contain_text("after audit_a, audit_b")
        expect(get('.map-node[data-wf-step="audit_a"] .wf-ratio-track')).to_have_count(1)
        expect(get('.map-node[data-wf-step="audit_a"] .wf-timing-pill.is-wait')).to_contain_text("wait 2.4s")
        expect(get('.map-node[data-wf-step="audit_a"] .wf-timing-pill.is-run')).to_contain_text("run 3s")
        expect(get('.map-node[data-wf-step="plan"] .wf-timing-pill.is-run')).to_contain_text("run 2s")
        expect(get('.map-node[data-wf-step="audit_b"] .wf-timing-pill.is-run')).to_contain_text("run 7.5s")
        expect(get('.map-node[data-wf-step="merge"] .wf-timing-pill.is-run')).to_have_text("run —")
        page.click("#tab-timeline")
        expect(get(".wf-timeline-legend")).to_contain_text("council")
        expect(get("#swimlane-wrap .swimlane-row[data-wf-step]")).to_have_count(4)
        expect(get('.swimlane-row[data-wf-step="audit_a"] [data-segment="wait"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="audit_a"] [data-segment="run"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="merge"] [data-segment="wait"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="merge"] [data-segment="run"]')).to_have_count(0)
        check_workflow_graph_resilience(page)
        to_chat(page)
        page.click("#toggle-right-btn")
        page.click("#panel-tab-details")
        get(".file-link").last.click()
        expect(get(".diff-file-head:focus")).to_contain_text("docs/web-ui.md")
        assert patches and all(path.endswith("/zephyr/diff") for path in patches)
        # ArrowDown while focused on a diff file header must not hijack session selection.
        page.keyboard.press("ArrowDown")
        expect(get(".run-title")).to_have_text("Zephyr")
        # Idle refresh while on Diff tab must not redundantly re-fetch full patch.
        patch_count = len(patches)
        refresh(page)
        assert len(patches) == patch_count, f"unexpected redundant diff fetch: {patches}"
        page.click("#close-right-btn")
        to_chat(page)
        page.click("#tab-skills")
        # Skill sets are cards: project skills, multi-skill packs, then singles.
        expect(get("#skills-shell .skill-card")).to_have_count(3)
        expect(get("#count-skills")).to_have_text("5")
        expect(get("#skills-shell .skill-strip")).to_contain_text("impeccable")
        pack = get('#skills-shell .skill-card[data-pack="mattpocock-skills"]')
        expect(pack).to_contain_text("2 skills")
        expect(pack).to_contain_text("grilling · tdd")
        pack.get_by_role("button", name="Turn off mattpocock").click()
        assert set(posts.pop()[1]["disabled"]) == {"tdd", "grilling"}
        expect(pack).to_contain_text("0 of 2 on")
        expect(pack).to_have_class(re.compile(r"\bis-off\b"))
        expect(get("#count-skills")).to_have_text("3")
        pack.get_by_role("button", name="Turn on mattpocock").click()
        assert posts.pop()[1]["disabled"] == []
        # Opening a card shows its skills; the set can load first as a whole.
        pack.locator(".skill-card-open").click()
        expect(get("#skills-shell h2")).to_have_text("mattpocock")
        expect(get("#skills-shell .skill-line")).to_have_count(2)
        get("#skills-shell").get_by_role("button", name="Pin all in mattpocock").click()
        assert set(posts.pop()[1]["pinned"]) >= {"impeccable", "tdd", "grilling"}
        get("#skills-shell .skill-line", has_text="tdd").get_by_role("button", name="Turn off tdd").click()
        assert posts.pop()[1]["disabled"] == ["tdd"]
        expect(get("#skills-shell")).to_contain_text("1 of 2 on")
        expect(get("#skills-shell .switch[aria-pressed=mixed]")).to_have_count(1)
        get("#skills-shell .skill-line", has_text="tdd").get_by_role("button", name="Turn on tdd").click()
        posts.pop()
        get("#skills-shell").get_by_role("button", name="Pin all in mattpocock").click()
        posts.pop()
        get("#skills-shell .skill-back").click()
        # A whole pinned set collapses to one chip in the loaded-first strip.
        expect(get("#skills-shell .skill-strip")).to_contain_text("all 2")
        get("#skills-shell .skill-strip").get_by_role("button", name="Stop loading mattpocock first").click()
        assert posts.pop()[1]["pinned"] == ["impeccable"]
        # Search reaches a single skill across sets.
        page.fill("#skills-search-input", "poteto")
        expect(get("#skills-shell .skill-line")).to_have_count(1)
        get("#skills-shell .skill-line", has_text="poteto-mode").get_by_role("button", name="Pin poteto-mode").click()
        expect(get("#skills-shell .skill-line", has_text="poteto-mode")).to_contain_text("Loaded first")
        page.click("#skills-preview-btn")
        expect(get("#skills-prompt-preview")).to_be_visible()
        expect(get("#skills-prompt-preview")).to_contain_text("poteto-mode")
        posts.pop()
        # Project-scope skills can be deleted after modal confirmation; global skills cannot.
        page.fill("#skills-search-input", "impeccable")
        expect(get("#skills-shell .skill-line").get_by_role("button", name="Delete")).to_have_count(0)
        page.fill("#skills-search-input", "")
        get('#skills-shell .skill-card[data-pack=":project"] .skill-card-open').click()
        project_row = get("#skills-shell .skill-line", has_text="project-craft")
        project_row.get_by_role("button", name="Delete").click()
        expect(get("#modal-box")).to_contain_text(
            'Delete "project-craft" and its skill folder permanently?'
        )
        with page.expect_response(
            lambda r: r.url.endswith("/api/skills/delete") and r.request.method == "POST"
        ):
            page.click("#confirm-skill-delete-btn")
        assert last_post("/api/skills/delete")[1] == {
            "project_root": "/work/dingo",
            "name": "project-craft",
        }
        expect(get("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(get("#skills-shell")).not_to_contain_text("project-craft")
        expect(get("#skills-shell .skill-card")).to_have_count(2)
        posts.pop()
        to_chat(page)
        page.fill("#main-input", "draft")
        page.click("#new-session-btn")
        expect(get("#main-input")).to_be_focused()
        expect(get("#main-input")).to_have_value("")
        page.fill("#main-input", "new draft")
        with page.expect_response(lambda r: "/api/runs?" in r.url):
            refresh(page)
        expect(get("#welcome-view")).to_be_visible()
        expect(get("#main-input")).to_have_value("new draft")
        assert not posts, posts
        page.click('[data-run-id="zephyr"]')
        expect(get("#main-input")).to_have_value("draft")
        page.click('[data-run-id="vega"]')
        expect(get("#main-input")).to_have_value("")
        page.click('[data-run-id="zephyr"]')
        expect(get("#main-input")).to_have_value("draft")
        expect(get("#timeline .turn-head strong").first).to_have_text("Alpha")
        expect(get("#timeline")).not_to_contain_text("Orchestrator")
        check_pack_menu(page)
        check_visible_role_names(page)
        check_auth_modal(page)
        for text in ("first", "second", "third"):
            page.fill("#main-input", text)
            page.click("#main-send-btn")
        waits = get("#timeline .msg-user", has=get(".msg-wait"))
        waits.nth(1).get_by_role("button", name="Remove").click()
        page.reload()
        expect(waits).to_have_count(2)
        expect(waits.last).to_contain_text("Waits for the message above")
        assert not posts, posts
        waits.last.get_by_role("button", name="Send now").click()
        expect(waits.first).to_contain_text("third")
        assert posts.pop()[0].endswith("/zephyr/cancel")
        for remaining in (1, 0):
            runs[1]["status"] = "completed"
            refresh(page)
            expect(waits).to_have_count(remaining)
        assert [p["prompt"] for _, p in posts] == ["third", "first"]
        assert posts[0][1]["message_id"] != posts[1][1]["message_id"]
        runs[1]["status"] = "running"
        refresh(page)
        at_work["hears"] = True
        page.fill("#main-input", "use tabs")
        page.click("#main-send-btn")
        expect(get("#main-input")).to_have_value("")
        page.wait_for_timeout(200)
        path, sent = last_post("/zephyr/steer")
        assert sent["body"] == "use tabs" and sent["wake_on_restart"], sent
        expect(waits).to_have_count(1)
        expect(waits).to_contain_text("finishes the current step")
        at_work["hears"] = False
        status_state["background_runs"] = ["zephyr"]
        refresh(page)
        get("#background-stop").click()
        expect(get("#background-work")).to_be_hidden()
        last_post("/zephyr/cancel")
        status_state["background_runs"] = []
        page.fill("#main-input", "unsent")
        page.click('[data-run-id="vega"]')
        page.reload()
        expect(get(".run-title")).to_have_text("Vega")
        page.click('[data-run-id="zephyr"]')
        original_prompt = runs[1]["prompt"]
        runs[1]["prompt"] = "long prompt " * 100
        page.reload()
        more = get("#timeline .more-btn").first
        # The first message is on the page only while somebody is near it.
        expect(get("#timeline .turn").last).to_be_visible()
        page.wait_for_timeout(300)
        get("#chat-scroll").evaluate("s => { s.scrollTop = -1e6; }")
        more.click()
        for status in ("completed", "running", "completed"):
            runs[1]["status"] = status
            refresh(page)
            # The control always names who is still working.
            expect(get("#main-stop-btn")).to_have_attribute("aria-label", "Stop Alpha" if status == "running" else "Stop Atlas")
            expect(more).to_have_text("Show less")
        more.click()
        expect(more).to_have_text("Show more")
        open_settings(page)
        page.click("#theme-btn")
        page.keyboard.press("Escape")
        for width in (1024, 900):
            page.set_viewport_size({"width": width, "height": 775})
            page.reload()
            expect(get(".run-title")).to_have_text("Zephyr")
            for selector in ("#main-input", "#main-send-btn", "#tab-checks", "#pick-model", "#pick-pack"):
                get(selector).click(trial=True)
            assert page.evaluate("document.documentElement.scrollWidth - innerWidth") <= 0, width
            page.click("#toggle-right-btn")
            expect(get("#right-pane")).to_be_in_viewport()
            page.click("#close-right-btn")
        runs[1]["prompt"] = original_prompt
        # A cancellation before the first agent event leaves the follow-up at seq 0.
        page.set_viewport_size({"width": 1440, "height": 900})
        events[:] = [dict(seq=0, role="user", event=dict(type="text_delta", text="devam"),
                         created_at_ms=NOW)]
        # This server took messages above and never recorded them, which the real one always does.
        page.evaluate("localStorage.removeItem('dingo.composer.taken.v1')")
        page.reload()
        messages = get("#timeline .msg-user .msg-body")
        expect(messages).to_have_text([runs[1]["prompt"], "devam"])
        # Command Palette (Ctrl+K): search commands, sessions, models, skills, and launch Find in chat
        page.keyboard.press("Control+k")
        expect(get("#cmd-palette-input")).to_be_visible()
        page.fill("#cmd-palette-input", "#tdd")
        expect(get("#cmd-palette-list")).to_contain_text("tdd")
        page.fill("#cmd-palette-input", "> Find in chat")
        page.press("#cmd-palette-input", "Enter")
        expect(get("#modal-box .message-result")).to_have_count(2)
        page.fill("#modal-box input", "survive a reconnect")
        page.press("#modal-box input", "Enter")
        expect(get("#timeline .msg:focus")).to_contain_text(runs[1]["prompt"])

        # Memory: notes in plain words; run summaries and storage terms stay out.
        page.click("#tab-memory")
        expect(get("#count-memory")).to_have_text("1")
        notes = get("#memory-list")
        expect(notes).to_contain_text("What your agents know about dingo")
        expect(notes).to_contain_text("Always keep message_id stable")
        expect(notes.locator(".note-source")).to_have_text("Written by Zephyr")
        for jargon in ("decision", "gotcha", "handoff", "role:", "reconnect work"):
            expect(notes).not_to_contain_text(jargon)
        page.fill("#memory-search-input", "nothing like this")
        expect(notes).to_contain_text("No note mentions")
        page.fill("#memory-search-input", "MESSAGE_ID")
        expect(notes.locator(".note")).to_have_count(1)
        page.fill("#memory-search-input", "")
        page.click('[data-memory-edit="1"]')
        page.fill("#note-title", "Updated reconnect rule")
        page.click("#note-save-btn")
        expect(notes).to_contain_text("Updated reconnect rule")
        assert memories_state[0]["tags"] == ["queue", "role:alpha"]
        page.click('[data-memory-edit="1"]')
        page.click('[data-memory-delete="1"]')
        page.click("#confirm-mem-delete-btn")
        # With nothing written yet, an example starts the first note.
        page.click("#memory-list .note-example >> nth=0")
        expect(get("#note-title")).to_have_value("Run the tests before you call something done")
        page.click("#note-save-btn")
        added = last_post("/api/memory")[1]
        assert added["title"] == added["body"] == "Run the tests before you call something done"
        assert "run_id" not in added and "kind" not in added
        expect(get("#modal-box")).to_be_hidden()

        # Skill Recommendation: task-based recommendations with reasons
        page.click("#tab-skills")
        page.fill("#skills-search-input", "write unit tests with tdd")
        page.press("#skills-search-input", "Enter")
        expect(get("#skill-recommend-results")).to_contain_text("Name matches: tdd")
        page.fill("#skills-search-input", "")

        # Scheduled checks & run action + Retrospective
        to_chat(page)
        page.click("#tab-checks")
        expect(get("#maintenance-card")).to_contain_text("Cargo tests")
        page.click('[data-maint-run="cargo-test"]')
        expect(get("#maintenance-card")).to_contain_text("passed")
        expect(get("#retrospective-card")).to_contain_text("Retry storm during reconnect")
        expect(get("#retrospective-card")).to_contain_text("role:Alpha")
        check_visible_role_names(page)
        expect(get("#retrospective-card")).to_contain_text("read retried twice on src/server.rs")
        expect(get("#retrospective-card")).to_contain_text("Queue deduplicated by message_id.")
        expect(get("#retrospective-card")).to_contain_text("Keep message_id idempotent across daemon restarts.")
        # Saving asks for the lesson in a person's words; it never copies the report.
        page.click("#retrospective-save-btn")
        expect(get("#note-title")).to_have_value("")
        page.fill("#note-title", "Reuse the message_id when you reconnect")
        page.click("#note-save-btn")
        expect(get("#retrospective-card")).to_contain_text("Note saved")
        assert last_post("/retrospective/save")[1]["title"] == "Reuse the message_id when you reconnect"
        assert retrospective_saved

        # Diff Review: summary, hunk & file approve/reject persistence
        check_change_kinds(page)
        page.click("#tab-diff")
        expect(get("#diff-review-summary")).to_contain_text("2 pending")
        first_hunk = get('.diff-hunk[data-hunk-id="0:0"]')
        first_hunk.get_by_role("button", name="Approve").click()
        expect(get("#diff-review-summary")).to_contain_text("1 approved")
        expect(get("#diff-review-summary")).to_contain_text("1 pending")
        expect(first_hunk).to_have_class(re.compile(r"is-approved"))
        # Switch away and back to verify persistence from /diff-review API
        to_chat(page)
        page.click("#tab-diff")
        expect(get("#diff-review-summary")).to_contain_text("1 approved")
        second_file_head = get('.diff-file[data-path="docs/web-ui.md"] .diff-file-head')
        second_file_head.get_by_role("button", name="Reject").click()
        expect(get("#diff-review-summary")).to_contain_text("1 rejected")
        # A rejection is of use only when the agent hears of it.
        draft = get("#main-input").input_value()
        get("#diff-review-summary").get_by_role("button", name="Ask for changes").click()
        expect(get("#tab-chat")).to_have_attribute("aria-selected", "true")
        expect(get("#main-input")).to_have_value(re.compile(r"I rejected these changes.*docs/web-ui\.md @@.*```diff\n[+-]", re.S))
        get("#main-input").fill(draft)
        page.click("#tab-diff")
        second_file_head.get_by_role("button", name="Approve").click()
        expect(get("#diff-review-summary")).to_contain_text("Ready to merge")

        # Costs & Agent Performance tab + keyboard navigation
        page.click("#tab-skills")
        page.click("#tab-costs")
        expect(get("#tab-costs")).to_have_attribute("aria-current", "page")
        expect(get("#pane-costs")).to_contain_text("$1.42")
        expect(get("#pane-costs")).to_contain_text("By Model")
        expect(get("#pane-costs")).to_contain_text("By Backend")
        expect(get("#pane-costs")).to_contain_text("Top Runs")
        expect(get("#pane-costs")).to_contain_text("Alpha")
        expect(get("#pane-costs")).not_to_contain_text("orchestrator")
        check_visible_role_names(page)
        page.click("#costs-scope-all")
        expect(get("#pane-costs")).to_contain_text("$3.85")
        page.click("#costs-subtab-performance")
        expect(get("#pane-costs")).to_contain_text("bugfix")
        expect(get("#pane-costs")).to_contain_text("codex / gpt-6.3-astra")
        expect(get("#pane-costs")).to_contain_text("80%")
        page.click("#costs-scope-project")
        expect(get("#pane-costs")).to_contain_text("100%")
        to_chat(page)
        # Identical prompts can be deliberate, separate turns.
        events[0]["event"]["text"] = runs[1]["prompt"]
        page.reload()
        expect(messages).to_have_text([runs[1]["prompt"], runs[1]["prompt"]])
        # Explicit error states never collapse into an empty list.
        check_error_states(page)
        # Huge tool output is windowed in the DOM with an explicit reveal toggle.
        check_large_tool_output(page)
        # A capped first page declares the hidden gap instead of lying.
        # A stale daemon with active runs explains why Reload cannot restart it yet.
        status_state.update(daemon_stale=True, active_runs=3, update_available=True)
        refresh(page)
        reload_btn = get("#reload-build-btn")
        expect(reload_btn).to_be_visible()
        expect(reload_btn).to_have_attribute("title", re.compile(r"3 active run"))
        reload_btn.click()
        expect(get("#toast-host")).to_contain_text("daemon will restart once 3 active run(s) finish")
        posts.pop()
        # Inside the terminal app, Reload would end the session, so it is not offered.
        status_state.update(can_reload=False)
        refresh(page)
        expect(reload_btn).to_be_hidden()
        status_state.pop("can_reload")
        status_state.update(daemon_stale=False, active_runs=0, update_available=False)
        runs.clear()
        page.reload()
        expect(get("#welcome-view")).to_be_visible()
        check_prompt_history(page)
        check_commands_of_the_agent(page)
        page.goto("http://localhost/")
        check_learn_command(page)
        check_reload_command(page)
        check_skill_candidate_card(page)
        check_modal_dirty_guard(page)
        check_settings_and_mcp(page)
        check_learning_settings(page)
        check_update_banner(page)
        check_onboarding_wizard(page)
        check_desktop_welcome_and_composer(page)
        check_first_run_with_little(page)
        check_claude_steps(page)
        check_run_end(page)
        check_thinking_and_titles(page)
        assert not errors, errors
        browser.close()


# Contrast of every visible text against the background it is really drawn on (WCAG 1.4.3),
# plus the 12px floor from DESIGN.md. Returns one line per offending element.
READABLE_TEXT = r"""
() => {
  const cv = document.createElement('canvas').getContext('2d', {willReadFrequently: true});
  const parse = c => { cv.clearRect(0,0,1,1); cv.fillStyle = '#000'; cv.fillStyle = c; cv.fillRect(0,0,1,1); const d = cv.getImageData(0,0,1,1).data; const a=d[3]/255; return [d[0],d[1],d[2],a]; };
  const over = (f,b) => { const a=f[3]; return [0,1,2].map(i => f[i]*a + b[i]*(1-a)).concat(1); };
  const lum = c => { const v=[0,1,2].map(i => { const x=c[i]/255; return x<=.04045 ? x/12.92 : ((x+.055)/1.055)**2.4; }); return .2126*v[0]+.7152*v[1]+.0722*v[2]; };
  const cr = (a,b) => { const x=lum(a), y=lum(b); return (Math.max(x,y)+.05)/(Math.min(x,y)+.05); };
  const out = new Map();
  const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  while (walk.nextNode()) {
    const t = walk.currentNode, el = t.parentElement; if (!t.data.trim() || !el) continue;
    const cs = getComputedStyle(el); if (cs.visibility==='hidden' || !el.getClientRects().length) continue;
    if (el.closest('button:disabled, [aria-disabled="true"], svg, option, .is-off, .sr-only, script, style')) continue;
    const r = el.getBoundingClientRect(); if (r.width<2 || r.height<2 || r.bottom<0 || r.top>innerHeight || r.right<0 || r.left>innerWidth) continue;
    const hit = document.elementFromPoint(Math.min(innerWidth-1,Math.max(0,r.left+Math.min(r.width/2,20))), Math.min(innerHeight-1,Math.max(0,r.top+r.height/2)));
    if (!hit || !(el.contains(hit) || hit.contains(el))) continue;
    let chain=[], op=1; for (let n=el; n; n=n.parentElement) { const c=getComputedStyle(n); op*=+c.opacity; const img=c.backgroundImage; let bg=parse(c.backgroundColor);
      if (img.includes('gradient') && n.matches('.btn-primary, .primary')) bg=parse(getComputedStyle(document.documentElement).getPropertyValue(n.matches('.danger')?'--red-solid':'--accent').trim());
      chain.push(bg); if (bg[3]===1) break; }
    if (op<.99) continue;
    let bg=[0,0,0,1]; chain.reverse().forEach(c => { bg=over(c,bg); });
    const fg=over(parse(cs.color),bg), size=parseFloat(cs.fontSize), bold=+cs.fontWeight>=700;
    const need=(size>=24||(size>=18.67&&bold))?3:4.5, got=cr(fg,bg);
    if (got<need-.02 || size<12) { const k=(el.id?'#'+el.id:'')+'.'+String(el.className&&el.className.baseVal===undefined?el.className:'').trim().split(/\s+/).join('.'); if(!out.has(k)) out.set(k,[+got.toFixed(2),size,t.data.trim().slice(0,28)]); }
  }
  return [...out].map(([k,v]) => k+' '+v.join(' | '));
}
"""


def test_readable_text():
    """Every main screen stays readable in both themes. See DESIGN.md."""
    offenders = []
    with sync_playwright() as p:
        browser = launch(p)
        for theme in ("dark", "light"):
            page = browser.new_page(viewport={"width": 1360, "height": 860})
            # The computers of GitHub draw slowly, and a click waits for two drawn frames.
            page.set_default_timeout(20000)
            page.add_init_script(f"localStorage.setItem('dingo.theme', '{theme}')")
            page.clock.set_fixed_time(ROUTINE_NOW)
            page.route("**/*", respond)
            page.route("**/api/routines*", lambda route: route.fulfill(json=routine_data()))
            page.goto(PRIVATE_LINK)
            expect(page.locator(".run-title")).to_have_text("Zephyr")

            def audit(screen):
                page.wait_for_timeout(350)
                offenders.extend(f"{theme} {screen}: {line}" for line in page.evaluate(READABLE_TEXT))

            audit("chat")
            # The open group keeps its state colors: teal for work, amber for what waits.
            for tone, token in (("busy", "--accent-text"), ("need", "--amber")):
                state = page.locator(f"#run-list .run-group.on .run-state.{tone}").first
                same = state.evaluate("""(n, token) => {
                    const probe = document.createElement('i');
                    probe.style.color = `var(${token})`;
                    n.append(probe);
                    const want = getComputedStyle(probe).color;
                    probe.remove();
                    return getComputedStyle(n).color === want;
                }""", token)
                assert same, f"{theme}: .{tone} lost {token} in the open group"
            waiting_decisions[:] = [decision(1, "question", QUESTION, "open"),
                                    decision(2, "assumption", dict(decided="Reports use A4"), "assumed")]
            refresh(page)
            for tab in ("map", "timeline", "checks", "waiting", "routines", "skills", "memory", "costs"):
                page.click(f"#tab-{tab}")
                audit(tab)
            page.click("#tab-routines")
            page.locator(".rt-note button").click()
            audit("routine window")
            page.keyboard.press("Escape")
            page.click("#tab-memory")
            page.click("#memory-add-open-btn")
            audit("window")
            page.keyboard.press("Escape")
            page.click("#sb-mode-bots")
            page.click("#new-bot-btn")
            audit("bot editor")
            page.locator(".bot-look-more summary").click()
            page.locator(".bot-look").scroll_into_view_if_needed()
            audit("bot editor parts")
            page.keyboard.press("Escape")
            discard = page.get_by_role("button", name="Discard")
            if discard.count():
                discard.click()
            page.click("#sb-mode-projects")
            page.click("#new-session-btn")
            audit("new session")
            page.click("#pick-model")
            audit("menu")
            page.keyboard.press("Escape")
            open_settings(page)
            for section in page.locator(".settings-nav-btn").all():
                section.click()
                audit("settings " + section.inner_text().strip())
            waiting_decisions.clear()
            page.evaluate("sessionStorage.clear()")
            page.goto("http://localhost/")
            expect(page.locator("#locked")).to_be_visible()
            audit("locked")
            page.close()
        browser.close()
    assert not offenders, "\n".join(offenders)


def test_a_page_in_the_file_preview():
    """An HTML file draws itself and nothing more. When it has scripts, the preview says that they are off."""
    calls, problems, asked = [], [], []
    # The browser itself opens a `preconnect`, past every route of this test, so something real has to listen.
    door = socket.create_server(("127.0.0.1", 0))

    def listen():
        while True:
            try:
                door.accept()[0].close()
            except OSError:
                return
            calls.append("connection")

    threading.Thread(target=listen, daemon=True).start()
    out = f"http://127.0.0.1:{door.getsockname()[1]}"
    link = f'<link rel="preconnect" href="{out}">'
    hostile = f"""<!doctype html><html><head>{link}<link rel="stylesheet" href="{out}/a.css"><meta http-equiv="refresh" content="0;url={out}/refresh">
        <style>h1 {{ color: rgb(1, 2, 3) }} body {{ background: url({out}/b.png) }}</style></head>
        <body onload="parent.postMessage('ran', '*')"><h1>Stands still</h1><img src="{out}/c.png"><iframe srcdoc='{link}'></iframe>
        <div><template shadowrootmode="open">{link}</template></div><script>parent.postMessage('ran', '*'); while (true) {{}}</script></body></html>"""
    pages = {"hostile.html": hostile, "press.html": "<button onclick='go()'>Go</button>", "plain.html": "<!doctype html><h1>Plain</h1>",
             "data.html": '<h1>Data</h1><script type="application/json">{}</script>'}
    files, kept = list(run_files), dict(open_files)
    for name, text in pages.items():
        run_files.append(dict(path=f"/work/dingo/{name}", shown=name, made=False, modified_ms=NOW, size=len(text), kind="html"))
        open_files[name] = dict(kind="html", text=text, editable=True)
    with sync_playwright() as p:
        browser = launch(p)
        for width in (1360, 900):
            page = browser.new_page(viewport={"width": width, "height": 760})
            page.set_default_timeout(5000)
            keep_errors(page, problems)
            page.add_init_script("if (top === window) { window.said = []; addEventListener('message', e => said.push(e.data)); }")
            page.route("**/*", respond)
            # Chromium also reports what the policy has stopped. Only what goes out comes here.
            page.route(out + "/**", lambda route: (asked.append(route.request.url), route.abort()))
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            page.click("#toggle-right-btn")
            page.click("#panel-tab-files")
            view = page.locator("#files-view")
            for name in pages:
                view.locator(".file-row", has_text=name).click()
                frame = view.locator("iframe")
                expect(frame).to_have_attribute("sandbox", "")
                note = view.locator(".page-bar span")
                if name in ("hostile.html", "press.html"):
                    expect(note).to_contain_text("Scripts are off")
                    box, bar = note.bounding_box(), view.bounding_box()
                    assert box["x"] >= bar["x"] and box["x"] + box["width"] <= bar["x"] + bar["width"] + 1, (width, box, bar)
                    assert note.evaluate("n => n.scrollWidth <= n.clientWidth")
                else:
                    expect(note).to_have_count(0)
                if name == "hostile.html":
                    inside = view.frame_locator("iframe")
                    expect(inside.locator("h1")).to_have_css("color", "rgb(1, 2, 3)")
                    page.wait_for_timeout(700)
                if name == "press.html":
                    # The source has no such page beside it.
                    view.get_by_role("button", name="Edit").click()
                    expect(note).to_have_count(0)
                    view.get_by_role("button", name="Done").click()
                    expect(note).to_have_count(1)
                view.get_by_label("All files").click()
            assert page.evaluate("said") == []
            page.close()
        browser.close()
    door.close()
    run_files[:] = files
    open_files.clear()
    open_files.update(kept)
    forget_requests()
    assert not calls and not asked, (calls, asked)
    assert not problems, problems


# The answer to "Run page" stays open, which a route of Playwright cannot do. `tell` gives it its lines.
LIVE_PAGE = """() => { const real = window.fetch; window.ran = []; window.told = [];
    window.fetch = (url, how) => { if (!/\\/file\\/run\\?/.test(url)) {
            if (/\\/page\\//.test(url)) told.push(...(JSON.parse(how.body).inputs || [{ type: 'copy' }]));
            return real(url, how); }
        const run = { url, key: how.headers['X-Dingo-Editor'], over: false };
        const body = new ReadableStream({ start: c => { run.say = news => c.enqueue(new TextEncoder().encode(news && JSON.stringify(news) + '\\n')); } });
        how.signal.addEventListener('abort', () => run.over = true);
        ran.push(run);
        return window.refuse ? Promise.resolve(new Response(JSON.stringify({ error: refuse }), { status: 400 })) : Promise.resolve(new Response(body)); };
    window.tell = news => ran[ran.length - 1].say(news); }"""
DOT = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="


def test_an_html_file_runs():
    """The states of a page that runs, what reaches it, and what ends it. `page_run.py` tries it with a real browser."""
    problems, opened, ready = [], [], dict(state="ready", enabled=True, has_browser=True, version="1", size=22_000_000, failure=None)
    setting = dict(ready)
    files, kept = list(run_files), dict(open_files)
    for name in ("try.html", "other.html"):
        run_files.append(dict(path=f"/work/dingo/{name}", shown=name, made=False, modified_ms=NOW, size=9, kind="html"))
        open_files[name] = dict(kind="html", text="<h1>Still</h1><script>1</script>", editable=True)
    with sync_playwright() as p:
        browser = launch(p)
        for width in (1360, 900):
            page = browser.new_page(viewport={"width": width, "height": 760})
            page.set_default_timeout(5000)
            keep_errors(page, problems)
            page.add_init_script(f"({LIVE_PAGE})()")
            page.route("**/*", respond)
            page.route("**/api/browser", lambda route: route.fulfill(json=setting))
            page.route("**/page/*", lambda route: route.fulfill(json=dict(ok=True, text="picked")))
            page.route("**/file/open?*", lambda route: (opened.append(route.request.url), route.fulfill(json=dict(ok=True))))
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            page.click("#toggle-right-btn")
            page.click("#panel-tab-files")
            view = page.locator("#files-view")
            note, still, box = view.locator(".page-bar span"), view.locator("iframe"), view.locator(".page-run textarea")
            press_ = lambda name: view.get_by_role("button", name=name, exact=True).click()

            def open_file(name="try.html"):
                view.locator(".file-row", has_text=name).click()
                expect(still).to_be_visible()

            def fits():
                bar = view.bounding_box()
                for n in view.locator(".page-bar > *").all():
                    at = n.bounding_box()
                    assert at["x"] >= bar["x"] and at["x"] + at["width"] <= bar["x"] + bar["width"] + 1, (width, n.text_content())

            # What keeps it from running, each with the way out.
            for change, says, way in (
                    (dict(enabled=False), "Browser testing is off", "Turn on in Settings"),
                    (dict(state="missing", enabled=False), "needs a small download", "Open Settings"),
                    (dict(has_browser=False), "install Google Chrome", None),
                    (dict(state="unsupported", has_browser=False), "only on a Mac", None)):
                setting.update(ready, **change)
                open_file()
                expect(note).to_contain_text(says)
                expect(view.get_by_role("button", name="Run page")).to_have_count(0)
                expect(view.get_by_role("button", name="Open in browser")).to_be_visible()
                fits()
                if way:
                    expect(view.get_by_role("button", name=way)).to_be_visible()
                view.get_by_label("All files").click()

            # Turned on in Settings, it is there at once.
            setting.update(ready, enabled=False)
            open_file()
            press_("Turn on in Settings")
            expect(page.locator("#browser-setting-control button.switch")).to_be_in_viewport()
            setting.update(ready)
            page.locator("#browser-setting-control button.switch").click()
            page.keyboard.press("Escape")
            expect(note).to_have_text("Scripts are off in this view.")
            press_("Open in browser")
            until_ = time.monotonic() + 5
            while not opened and time.monotonic() < until_:
                page.wait_for_timeout(20)
            assert opened and "path=%2Fwork%2Fdingo%2Ftry.html" in opened.pop(), opened

            # Nothing runs before somebody says so.
            assert page.evaluate("ran.length") == 0
            press_("Run page")
            expect(note).to_have_text("Starting…")
            expect(still).to_have_count(0)
            fits()
            assert page.evaluate("ran[0].key") == ACCESS_KEY and ACCESS_KEY not in page.evaluate("ran[0].url")
            page.evaluate("tell({ page: 'p1' }); tell({ image: '%s' })" % DOT)
            expect(note).to_contain_text("press Esc twice")
            expect(view.locator(".page-run img")).to_have_attribute("src", re.compile("^data:image/jpeg"))

            # What the user does reaches the page, in its order.
            def told():
                seen = page.evaluate("told.splice(0)")
                return [n for n in seen if n["type"] not in ("move", "resize")]

            box.click(position=dict(x=30, y=40))
            page.keyboard.type("s")
            page.keyboard.press("Tab")
            page.keyboard.press("Shift+ArrowLeft")
            box.evaluate("b => { b.value = 'â'; b.dispatchEvent(new InputEvent('input')); }")
            box.dispatch_event("wheel", dict(deltaY=50, deltaX=0))
            page.wait_for_timeout(300)
            seen = told()
            assert [(n["type"], n.get("key") or n.get("text"), n.get("down")) for n in seen] == [
                ("button", None, True), ("button", None, False), ("key", "s", True), ("key", "s", False), ("key", "Tab", True), ("key", "Tab", False),
                ("key", "Shift", True), ("key", "ArrowLeft", True), ("key", "ArrowLeft", False), ("key", "Shift", False), ("text", "â", None), ("wheel", None, None)], seen
            assert abs(seen[0]["x"] - 30) < 1 and abs(seen[0]["y"] - 40) < 1 and seen[7]["modifiers"] == 8, seen
            # Dingo keeps its own shortcuts.
            page.keyboard.press("Meta+k" if sys.platform == "darwin" else "Control+k")
            page.wait_for_timeout(100)
            assert not [n for n in told() if n.get("key") == "k"]
            page.keyboard.press("Escape")

            # The page asks, and waits.
            page.evaluate("tell({ dialog: { kind: 'prompt', message: 'Your name?', suggested: 'Nobody' } })")
            asks = page.get_by_role("alertdialog", name="Message of the page")
            expect(asks).to_contain_text("The page says: Your name?")
            expect(asks.get_by_label("Your answer")).to_be_focused()
            asks.get_by_label("Your answer").fill("Şule")
            page.keyboard.press("Enter")
            expect(asks).to_have_count(0)
            expect(box).to_be_focused()
            page.wait_for_timeout(100)
            assert {"type": "answer", "accept": True, "text": "Şule"} in told()
            page.evaluate("tell({ dialog: { kind: 'confirm', message: 'Sure?', suggested: '' } })")
            asks.get_by_role("button", name="Cancel").click()
            page.wait_for_timeout(100)
            assert {"type": "answer", "accept": False, "text": None} in told()

            page.evaluate("tell({ blocked: ['cdn.example.com:443', 'a.example:443', 'b.example:80'] })")
            expect(note).to_have_text("Blocked here: cdn.example.com, a.example and 1 more.")
            fits()
            # The keyboard gets out again.
            box.focus()
            page.keyboard.press("Escape")
            page.keyboard.press("Escape")
            expect(view.get_by_role("button", name="Reload")).to_be_focused()

            press_("Reload")
            assert page.evaluate("ran.map(r => r.over)") == [True, False]
            page.evaluate("tell({ page: 'p2' }); tell({ image: '%s' })" % DOT)
            press_("Stop")
            expect(still).to_be_visible()
            assert page.evaluate("ran[1].over")

            # Each end has its reason.
            for state, says in (("stuck", "stopped answering"), ("unused", "10 minutes"), ("closed", "has ended")):
                view.get_by_role("button", name=re.compile("^Run ")).click()
                page.evaluate("s => { tell({ page: 'p' }); tell({ state: s }); }", state)
                expect(note).to_contain_text(says)
                expect(still).to_be_visible()
            page.evaluate("refuse = 'The page did not start. (socket 7)'")
            press_("Run again")
            expect(note).to_have_text("The page did not start.")
            expect(note).to_have_attribute("title", re.compile("socket 7"))
            page.evaluate("refuse = null")

            # Another session ends it at once, and its file comes back with the buttons of a page that does not run.
            # In a narrow window the panel lies over the list of sessions.
            if width == 1360:
                view.get_by_role("button", name=re.compile("^Run ")).click()
                page.evaluate("tell({ page: 'p' }); tell({ image: '%s' })" % DOT)
                expect(note).to_contain_text("press Esc twice")
                page.click('.run-row[data-run-id="orion"]')
                page.wait_for_function("ran[ran.length - 1].over")
                page.click('.run-row[data-run-id="zephyr"]')
                expect(still).to_be_visible()
                expect(view.get_by_role("button", name=re.compile("^Run "))).to_be_visible()
                expect(view.get_by_role("button", name="Stop", exact=True)).to_have_count(0)

            # Whatever takes the picture away ends the page. The next line it gets is enough.
            for leave in (lambda: view.get_by_label("All files").click(), lambda: page.click("#close-right-btn")):
                view.get_by_role("button", name=re.compile("^Run ")).click()
                page.evaluate("tell({ page: 'p' }); tell({ image: '%s' })" % DOT)
                expect(note).to_contain_text("press Esc twice")
                leave()
                page.evaluate("ran[ran.length - 1].say('\\n')")
                page.wait_for_function("ran[ran.length - 1].over")
                if page.locator(".file-row").count():
                    open_file()
            page.close()
        browser.close()
    run_files[:] = files
    open_files.clear()
    open_files.update(kept)
    forget_requests()
    assert not problems, problems


def test_a_row_with_a_long_button_can_be_read():
    """A button never takes the room of the text beside it, and never leaves its box."""
    # Every row, in the chat and on the page "Needs you": how wide its text is, and what sticks out.
    squeezed = """scope => [...document.querySelectorAll(scope + ' .waiting-row')].filter(row => row.offsetParent).flatMap(row => {
        const box = row.getBoundingClientRect(), found = [];
        const text = row.querySelector('strong').parentElement.getBoundingClientRect();
        if (text.width < Math.min(200, box.width - 1)) found.push(`${Math.round(text.width)} px for "${row.textContent.slice(0, 40)}"`);
        for (const n of row.querySelectorAll('*')) { const r = n.getBoundingClientRect();
            if (r.width && (r.right > box.right + 1 || r.left < box.left - 1 || n.scrollWidth > n.clientWidth + 1 && n.matches('button')))
                found.push(`${n.tagName} "${n.textContent.slice(0, 40)}" leaves its box`); }
        return found; })"""
    saved, problems = [dict(r) for r in runs], []
    runs[6]["status"] = "ready_for_merge"
    mine = lambda *about: dict(decision(*about), run_id="zephyr")
    long = dict(decided=("Deleted notes are gone at once, there is no bin. " * 5)[:240], because="Others do.",
                instead=("Keep deleted notes for thirty days, then remove them, and say so in Settings now")[:80])
    assert len(long["decided"]) == 240 and len(long["instead"]) == 80
    waiting_decisions[:] = [
        mine(1, "assumption", long, "assumed"),
        mine(2, "assumption", dict(long, instead="K" * 80), "assumed"),
        mine(3, "assumption", dict(decided=long["decided"]), "assumed"),
        mine(4, "question", dict(title=long["decided"], recommended="a", reversible=True,
                                 options=[dict(id="a", label="A" * 60), dict(id="b", label="B")]), "assumed")]
    with sync_playwright() as p:
        browser = launch(p)
        for width in (1360, 768, 320):
            page = browser.new_page(viewport={"width": width, "height": 760})
            page.set_default_timeout(5000)
            keep_errors(page, problems)
            page.route("**/*", respond)
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-decisions .waiting-row")).to_have_count(3)
            if width == 1360:
                page.click("#toggle-right-btn")
                expect(page.locator("#right-pane")).to_be_visible()
            page.locator("#run-decisions .waiting-row").nth(1).scroll_into_view_if_needed()
            assert not page.evaluate(squeezed, "#run-decisions"), (width, page.evaluate(squeezed, "#run-decisions"))
            # The buttons of an assumption stand below its text, wherever it is shown.
            below = """n => n.querySelector('.waiting-acts').getBoundingClientRect().top >= n.querySelector('strong').getBoundingClientRect().bottom"""
            assert page.locator('#run-decisions [data-decision="1"]').evaluate(below)
            if not page.locator("#tab-waiting").is_visible():
                page.click("#show-left-btn")
            page.click("#tab-waiting")
            expect(page.locator("#waiting-list .waiting-row").first).to_be_visible()
            assert page.locator('#waiting-list [data-decision="1"]').evaluate(below)
            assert not page.evaluate(squeezed, "#waiting-list"), (width, page.evaluate(squeezed, "#waiting-list"))
            page.close()
        browser.close()
    waiting_decisions.clear()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def diff_lines(old, new, *rows):
    """The lines of a block as the server sends them, numbered from `old` and `new`."""
    out = []
    for row in rows:
        kind = {"+": "add", "-": "delete", " ": "context"}[row[0]]
        out.append(dict(kind=kind, old_line=None if kind == "add" else old, new_line=None if kind == "delete" else new, text=row[1:]))
        old += kind != "add"
        new += kind != "delete"
    return out


def price_diff(*rows, start=10, path="src/price.rs"):
    lines = diff_lines(start, start, *rows)
    add, gone = (sum(line["kind"] == k for line in lines) for k in ("add", "delete"))
    return dict(path=path, old_path=None, status="modified", additions=add, deletions=gone, hunks=[
        dict(id=path + ":0", header=f"@@ -{start},9 +{start},9 @@ fn price()", old_start=start, old_count=9,
             new_start=start, new_count=9, additions=add, deletions=gone, lines=lines)])


PRICE = [" fn price() {", "-    let rate = 1;", "+    let rate = 2;", "+    let tax = `x`;", "     rate * tax", " }"]


def meeting_page(browser, active, saved=()):
    """A page with a recording that the test changes through `active`. Returns the page and what it posted."""
    posted = []
    page = browser.new_page(viewport={"width": 1360, "height": 860})
    page.set_default_timeout(5000)
    page.route("**/*", respond)

    def answer():
        return {"available": True, "missing": [], "output_dir": "/tmp/dingo-meetings", "lang": "tr", "bot_id": None,
                "installed_languages": [{"code": "tr", "label": "Turkish (tr)"}], "active": active or None,
                "recent_files": [dict(name=name, title=title, path="/tmp/dingo-meetings/" + name, modified=1700000000, size=9)
                                 for name, title in [*saved, *([(active["file_name"], active["title"])] if active else [])]]}

    def meetings(route):
        request, path = route.request, urlparse(route.request.url).path
        if path.endswith("/file"):
            name = parse_qs(urlparse(request.url).query)["name"][0]
            return route.fulfill(json=dict(name=name, title=dict(saved)[name], path="/tmp/" + name,
                                           content=f"# {dict(saved)[name]}\n\n- **[00:04] Others:** An old line.\n"))
        if request.method == "POST":
            body, what = request.post_data_json, path.rsplit("/", 1)[1]
            posted.append((what, body))
            if what == "rename-speaker":
                for entry in active["entries"]:
                    if entry["channel"] == body["from"]:
                        entry["channel"] = body["to"]
            if what == "rename":
                active["title"] = body["title"]
            if what.startswith("rename"):
                return route.fulfill(json=dict(name=body["name"], title=body.get("title", ""), path="", content=""))
        return route.fulfill(json=answer())

    page.route(re.compile(r"/api/meetings"), meetings)
    page.goto(PRIVATE_LINK)
    return page, posted


def recorded(count=2, **more):
    return dict(id="m1", title="Sync", lang="tr", file_name="now.md", file_path="/tmp/dingo-meetings/now.md", elapsed_secs=61,
                silent_secs=0, mic_level=10, sys_level=10, warnings=[], partial_mic="", partial_system="",
                entries=[dict(channel="Others", timestamp=f"00:{n:02}", text=f"Line {n}") for n in range(count)], **more)


def test_meeting_while_it_records():
    """The page follows the recording and leaves alone what somebody types."""
    problems = []
    with sync_playwright() as playwright:
        browser = launch(playwright)
        active = recorded(60)
        page, posted = meeting_page(browser, active, [("old.md", "Weekly")])
        keep_errors(page, problems)
        get = page.locator
        get("#tab-meetings").click()
        note = get(".meetings-bookmark-bar input")
        rows = get("#meetings-reader .mt-row")
        expect(rows).to_have_count(60)
        # It is in the list once.
        expect(get("#meetings-list .meetings-item")).to_have_count(2)

        def goes_on(line, **change):
            active["entries"].append(dict(channel="Others", timestamp="01:30", text=line))
            active.update(elapsed_secs=active["elapsed_secs"] + 7, **change)
            expect(rows.last).to_contain_text(line)
            expect(get("#meetings-list")).to_contain_text(f"{active['elapsed_secs'] // 60:02}:{active['elapsed_secs'] % 60:02}")

        # A note keeps its text, the caret and the focus while time, levels and lines go on.
        note.click()
        page.keyboard.type("Ask about the budget")
        note.evaluate("n => n.setSelectionRange(3, 3)")
        rows.first.evaluate("n => { n.kept = true; }")
        goes_on("A new line", mic_level=80, partial_mic="I am say")
        expect(get(".meetings-live-partial")).to_have_text("You: I am say")
        assert get(".meetings-meter-fill").first.evaluate("n => n.style.width") == "80%"
        goes_on("Another line", partial_mic="")
        expect(get(".meetings-live-partial")).to_have_count(0)
        assert note.evaluate("n => [n.value, n.selectionStart, n === document.activeElement]") == ["Ask about the budget", 3, True]
        assert rows.first.evaluate("n => n.kept"), "a line that did not change was drawn again"

        # Reading further up stays there; at the end the page follows.
        reader = get("#meetings-reader")
        reader.evaluate("n => { n.scrollTop = 200; }")
        goes_on("While reading")
        assert reader.evaluate("n => n.scrollTop") == 200
        reader.evaluate("n => { n.scrollTop = n.scrollHeight; }")
        goes_on("At the end")
        page.wait_for_function("n => n.scrollHeight - n.scrollTop - n.clientHeight < 2", arg=reader.element_handle())

        # Lines leave at the front of a long meeting, and an echo leaves in the middle.
        del active["entries"][:10]
        del active["entries"][20]
        goes_on("After the cut")
        expect(rows).to_have_count(54)
        assert rows.locator(".mt-text").all_inner_texts()[:2] == ["Line 10", "Line 11"]
        expect(note).to_have_value("Ask about the budget")

        # A name can be given now, for all lines.
        rows.first.get_by_role("button", name="Others").click()
        page.locator("#modal-box input").fill("Ayşe")
        page.locator("#modal-box .btn-primary").click()
        expect(rows.last).to_contain_text("Ayşe")
        expect(rows.first).to_contain_text("Ayşe")
        assert posted.pop() == ("rename-speaker", {"name": "now.md", "from": "Others", "to": "Ayşe"})

        # So can a title, and the seconds do not take it away.
        reader.get_by_role("button", name="Sync").click()
        title = get(".meetings-title-edit")
        title.fill("Budget")
        goes_on("While naming it")
        expect(title).to_have_value("Budget")
        expect(title).to_be_focused()
        title.press("Enter")
        expect(reader.get_by_role("button", name="Budget")).to_be_visible()
        expect(get("#meetings-list")).to_contain_text("Budget")
        assert posted.pop() == ("rename", {"name": "now.md", "title": "Budget"})

        # An older meeting is read and renamed meanwhile, and the note is still there afterwards.
        get("#meetings-list").get_by_role("button", name="Weekly", exact=False).first.click()
        expect(rows).to_have_count(1)
        reader.get_by_role("button", name="Weekly").click()
        title.fill("Weekly, renamed")
        title.evaluate("n => n.setSelectionRange(2, 2)")
        active["elapsed_secs"] = 600
        expect(get("#meetings-list")).to_contain_text("10:00")
        active["elapsed_secs"] = 660
        expect(get("#meetings-list")).to_contain_text("11:00")
        assert title.evaluate("n => [n.value, n.selectionStart, n === document.activeElement]") == ["Weekly, renamed", 2, True]
        title.press("Escape")
        get("#meetings-list .meetings-item").first.click()
        expect(note).to_have_value("Ask about the budget")
        note.press("Enter")
        expect(note).to_have_value("")
        assert posted.pop() == ("bookmark", {"text": "Ask about the budget"})
        browser.close()
    assert not problems, problems


def test_meeting_problem_is_seen_everywhere():
    """A side that is not recorded is told on every page, once, also after a reload."""
    problems = []
    with sync_playwright() as playwright:
        browser = launch(playwright)
        active = recorded(1)
        page, _ = meeting_page(browser, active)
        keep_errors(page, problems)
        get = page.locator
        toasts, row = get(".toast.error"), get("#tab-meetings")
        # The app was opened again during the recording, and nobody has looked at Meetings since.
        expect(row).to_contain_text("01:01")
        expect(toasts).to_have_count(0)
        lost = "The other side is not being recorded. Start a new recording."
        active["warnings"] = [lost]
        expect(toasts).to_contain_text(lost)
        expect(row).to_contain_text("Check")
        expect(row).to_have_attribute("title", "This meeting is not recorded completely")
        for elapsed in (70, 80):
            active["elapsed_secs"] = elapsed
            expect(row).to_contain_text(f"01:{elapsed - 60}")
        expect(toasts).to_have_count(1)
        # A second fault is news. The first is not told again, also not after a reload.
        mute = "No sound from your microphone yet."
        active["warnings"] = [lost, mute]
        expect(toasts).to_have_count(2)
        expect(toasts.last).to_contain_text(mute)
        page.reload()
        expect(row).to_contain_text("01:20")
        expect(toasts).to_have_count(0)
        # It leads to the meeting, where both stay until they are over.
        active["warnings"] = [lost, "A third fault."]
        toasts.get_by_role("button", name="Show meeting").click()
        expect(get("#meetings-reader")).to_contain_text(lost)
        expect(get("#meetings-reader")).to_contain_text("A third fault.")
        expect(get("#meetings-reader")).not_to_contain_text(mute)
        # The next meeting tells its own.
        active.update(id="m2", warnings=[lost])
        expect(toasts.filter(has_text=lost)).to_have_count(1)
        # Without a recording nothing is asked again.
        active.clear()
        expect(get("#count-meetings")).not_to_contain_text("●")
        browser.close()
    assert not problems, problems


def test_the_agent_gets_the_whole_meeting():
    """A long meeting goes out word for word. One that is too long says on the page that it goes in parts."""
    problems, sent = [], []
    lines = [f"- **[{n // 60:02}:{n % 60:02}] Ayşe:** Satır {n}, bütçe ve ölçüm üzerine uzunca bir cümle daha." for n in range(2600)]
    content, parts = "# Uzun\n\n" + "\n".join(lines), [0]
    assert 200_000 < len(content.encode()) < 240_000

    def meeting(route):
        query = parse_qs(urlparse(route.request.url).query)
        asked.append((query.get("for"), query.get("used")))
        text = "Read every file before you answer." if parts[0] and query.get("for") else content
        route.fulfill(json=dict(name="meeting-1_sync.md", title="Uzun", path="/tmp/dingo-meetings/meeting-1_sync.md", content=text, parts=parts[0]))

    def start(route):
        if route.request.method != "POST":
            return route.fallback()
        sent.append(route.request.post_data_json["prompt"])
        route.fulfill(status=201, json=dict(ok=True, run_id="vega"))

    with sync_playwright() as playwright:
        browser = launch(playwright)
        page = browser.new_page(viewport={"width": 1360, "height": 860})
        page.set_default_timeout(8000)
        keep_errors(page, problems)
        asked = []
        page.route("**/*", respond)
        page.route("**/api/meetings/file*", meeting)
        page.route("**/api/runs", start)
        page.goto(PRIVATE_LINK)
        get = page.locator
        get("#tab-meetings").click()
        get("#meeting-summarize-btn").click()
        expect(get("#composer-quotes")).to_contain_text("Meeting: Uzun")
        began = time.monotonic()
        page.click("#main-send-btn")
        for _ in range(100):
            if sent:
                break
            page.wait_for_timeout(50)
        assert time.monotonic() - began < 4, "the page stood still"
        missing = [line for line in lines if line not in sent[0]]
        assert not missing, f"{len(missing)} of {len(lines)} lines are missing, the first is {missing[0]}"
        assert asked[-1] == (["draft"], ["0"]), asked

        # Into an open chat, beside what is there. The person reads that it goes in parts.
        page.reload()
        get('.run-row[data-run-id="vega"]').click()
        parts[0] = 7
        for count in (1, 2):
            page.click("#composer-add-btn")
            page.click("#attach-meeting-btn")
            get(".pop .opt", has_text="Weekly Sync").click()
            expect(get("#composer-quotes .composer-quote")).to_have_count(count)
        expect(get(".toast").last).to_contain_text("too long for one message, so the agent reads it in 7 parts")
        expect(get("#composer-quotes")).to_contain_text("in 7 parts")
        assert asked[-2:] == [(["vega"], ["0"]), (["vega"], ["34"])], asked
        browser.close()
    assert not problems, problems


def meeting_desk(browser, problems):
    """A page whose requests for a meeting, for an upload and for a new session wait until the test answers them."""
    page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
    page.set_default_timeout(5000)
    keep_errors(page, problems)
    asked, uploads, starts = [], [], []
    page.route("**/*", respond)
    page.route("**/api/meetings/file*", lambda route: asked.append(route) if "for=" in route.request.url else route.fallback())
    page.route("**/api/attachments", lambda route: uploads.append(route))
    page.route("**/api/runs", lambda route: starts.append(route) if route.request.method == "POST" else route.fallback())
    page.goto(PRIVATE_LINK)
    expect(page.locator('.run-row[data-run-id="vega"]')).to_be_visible()

    def wait_for(held, count=1):
        for _ in range(100):
            if len(held) >= count:
                return held[count - 1]
            page.wait_for_timeout(30)
        raise AssertionError(f"{len(held)} of {count} requests")

    def summarize():
        page.click("#tab-meetings")
        page.click("#meeting-summarize-btn")

    def bot(name):
        page.click("#sb-mode-bots")
        page.locator("#bot-list .bot-row", has_text=name).first.click()
        expect(page.locator("#bot-chat-empty")).to_be_visible()

    def attach():
        page.click("#composer-add-btn")
        page.click("#attach-meeting-btn")
        page.locator(".pop:not(.bye) .opt", has_text="Weekly Sync").click()

    page.wait_for, page.summarize, page.bot, page.attach = wait_for, summarize, bot, attach
    return page, asked, uploads, starts


def a_meeting(text="The words of the meeting", **more):
    return dict(name="meeting-1_sync.md", title="Weekly", path="", content=text, **{"parts": 0, "draft": None, **more})


def asked_for(route):
    query = parse_qs(urlparse(route.request.url).query)
    return query["for"][0], int(query["used"][0])


def test_a_meeting_stays_with_its_own_message():
    """Whoever leaves the message about a meeting finds nothing of it in another one, also when the meeting comes late."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        remembered = "localStorage.getItem('dingo.meetingChats')"

        # It comes while a bot has the message box.
        page, asked, _, starts = meeting_desk(browser, problems)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        page.summarize()
        late = page.wait_for(asked)
        page.bot("Hunter")
        expect(box).to_have_value("")
        late.fulfill(json=a_meeting())
        page.wait_for_timeout(300)
        expect(quotes).to_have_count(0)
        box.fill("Look at the tests")
        box.press("Enter")
        sent = page.wait_for(starts)
        assert (sent.request.post_data_json["bot_id"], sent.request.post_data_json["trigger"]) == ("hunter", "bot_chat")
        sent.fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        assert page.evaluate(remembered) is None, "the meeting leads to the chat of a bot"
        page.close()

        # It comes, or fails, while a plain new session has the box. The words written there stay.
        for answer in (dict(json=a_meeting()), dict(status=500, json=dict(error="no such file"))):
            page, asked, _, starts = meeting_desk(browser, problems)
            box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
            page.click("#new-session-btn")
            box.fill("My own words")
            page.summarize()
            expect(box).to_have_value(re.compile("Summarize this meeting"))
            late = page.wait_for(asked)
            page.click("#new-session-btn")
            expect(box).to_have_value("My own words")
            late.fulfill(**answer)
            page.wait_for_timeout(300)
            expect(quotes).to_have_count(0)
            expect(page.locator(".toast.error")).to_have_count(0)
            box.press("Enter")
            sent = page.wait_for(starts)
            body = sent.request.post_data_json
            assert (body["prompt"], body.get("trigger"), body.get("bot_id")) == ("My own words", None, None), body
            sent.fulfill(status=500, json=dict(error="no disk space"))
            expect(box).to_have_value("My own words")
            page.close()

        # Who comes back finds what they wrote about the meeting, and it goes to the bot for meetings.
        page, asked, _, starts = meeting_desk(browser, problems)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        page.summarize()
        page.wait_for(asked).fulfill(json=a_meeting())
        expect(quotes).to_have_count(1)
        box.press("End")
        box.type(" Only the budget.")
        page.locator('.run-row[data-run-id="vega"]').click()
        expect(quotes).to_have_count(0)
        page.summarize()
        page.wait_for(asked, 2).fulfill(json=a_meeting())
        expect(quotes).to_have_count(1)
        expect(box).to_have_value("Summarize this meeting with key takeaways and decisions. Only the budget.")
        box.press("Enter")
        sent = page.wait_for(starts)
        body = sent.request.post_data_json
        assert (body["trigger"], body["project_root"]) == ("meeting_notes", "/tmp/dingo-meetings"), body
        assert "The words of the meeting" in body["prompt"]
        sent.fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        assert json.loads(page.evaluate(remembered)) == {"meeting-1_sync.md": "vega"}
        page.close()
        browser.close()
    assert not problems, problems


def test_every_message_box_has_its_own_pictures_and_quotes():
    """What is added to the message for one bot stays there, also when it arrives while another one is open."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        page, asked, uploads, _ = meeting_desk(browser, problems)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        pictures = page.locator("#composer-attachments .composer-att-item")
        page.bot("Hunter")
        page.attach()
        page.set_input_files("#image-file", dict(name="a.png", mimeType="image/png", buffer=PNG_BYTES))
        meeting, picture = page.wait_for(asked), page.wait_for(uploads)
        page.bot("Watchdog")
        meeting.fulfill(json=a_meeting())
        path = "/Users/me/.local/share/dingo/attachments/draft/a.png"
        picture.fulfill(json=dict(path=path, reference=f"[image: {path}] "))
        page.wait_for_timeout(300)
        for name, count, text in (("Watchdog", 0, ""), ("Hunter", 1, "[image 1] "), ("Watchdog", 0, "")):
            page.bot(name)
            expect(quotes).to_have_count(count)
            expect(pictures).to_have_count(count)
            expect(box).to_have_value(text)
        browser.close()
    assert not problems, problems


def test_meetings_of_one_message_share_its_room():
    """Two meetings attached at once: the second is measured with the first, and its parts wait in the same place."""
    problems, draft = [], "0b0e7a52-6f0d-4c1b-9a53-1f1a2b3c4d5e"
    with sync_playwright() as p:
        browser = launch(p)
        page, asked, _, starts = meeting_desk(browser, problems)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        page.click("#new-session-btn")
        box.fill("Compare them")
        page.attach()
        page.attach()
        first = page.wait_for(asked)
        page.wait_for_timeout(300)
        assert len(asked) == 1, [asked_for(route) for route in asked]
        assert asked_for(first) == ("draft", 0)
        box.press("Enter")
        expect(page.locator("#toast-host")).to_contain_text("The meeting is being attached")
        words = "ş" * 1000
        first.fulfill(json=a_meeting(words, parts=3, draft=draft))
        second = page.wait_for(asked, 2)
        assert asked_for(second) == (draft, 2000)
        # A meeting that cannot be read holds up nothing.
        second.fulfill(status=500, json=dict(error="no such file"))
        expect(page.locator(".toast.error")).to_contain_text("no such file")
        page.attach()
        page.wait_for(asked, 3).fulfill(json=a_meeting("Short"))
        expect(quotes).to_have_count(2)
        assert not starts
        box.press("Enter")
        sent = page.wait_for(starts)
        assert sent.request.post_data_json["meeting_draft"] == draft
        # The message can go out again when the start fails.
        sent.fulfill(status=500, json=dict(error="no disk space"))
        expect(quotes).to_have_count(2)
        box.press("Enter")
        again = page.wait_for(starts, 2)
        assert again.request.post_data_json["meeting_draft"] == draft
        again.fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        browser.close()
    assert not problems, problems


def a_picture(name="a.png"):
    path = f"/Users/me/.local/share/dingo/attachments/draft/{name}"
    return dict(path=path, reference=f"[image: {path}] ")


def comes_too_late(page, route, **answer):
    # The browser has given the request up, so there may be nobody to take the answer.
    try:
        route.fulfill(**answer)
    except Error:
        pass
    page.wait_for_timeout(300)


def drop_picture(page):
    page.evaluate("""name => {
        const data = new DataTransfer();
        data.items.add(new File(['png'], name, { type: 'image/png' }));
        document.querySelector('main .composer-card').dispatchEvent(new DragEvent('drop', { dataTransfer: data, bubbles: true, cancelable: true }));
    }""", "b.png")


def paste_picture(page):
    # WebKit gives a made-up paste event no data, so it is put there.
    page.evaluate("""() => {
        const file = new File(['png'], 'c.png', { type: 'image/png' });
        const event = new Event('paste', { bubbles: true, cancelable: true });
        event.clipboardData = { items: [{ kind: 'file', type: 'image/png', getAsFile: () => file }] };
        document.getElementById('main-input').dispatchEvent(event);
    }""")


def test_nothing_is_attached_while_a_session_starts():
    """What is added after the first message went out has no session yet. The page says so, and nothing turns up elsewhere."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        page, asked, uploads, starts = meeting_desk(browser, problems)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        pictures, waits = page.locator("#composer-attachments .composer-att-item"), page.locator(".toast", has_text="Add this in a moment")
        image = dict(name="a.png", mimeType="image/png", buffer=PNG_BYTES)
        page.route("**/api/dictation", lambda route: route.fulfill(json=dict(ready=True, available=True)))
        page.reload()
        expect(page.locator("#dictate-btn")).to_be_visible()
        page.click("#new-session-btn")
        box.fill("Look at the daemon restarts")
        box.press("Enter")
        start = page.wait_for(starts)
        box.fill("And then ")

        def quote():
            select_quote_text(page.locator("#timeline .msg-user .bubble").last, "daemon restarts")
            page.click("#quote-fab")

        def mention():
            box.fill("@Weekly")
            page.locator("#slash-popup .slash-item", has_text="Weekly Sync").click()
            expect(box).to_have_value("@Weekly")
            box.fill("And then ")

        ways = dict(choose=lambda: page.set_input_files("#image-file", image), drop=lambda: drop_picture(page),
                    paste=lambda: paste_picture(page), menu=page.attach, mention=mention, quote=quote,
                    dictate=lambda: page.click("#dictate-btn"))
        for name, add in ways.items():
            page.evaluate("document.getElementById('toast-host').replaceChildren()")
            add()
            expect(waits, name).to_have_count(1)
        page.wait_for_timeout(200)
        assert not uploads and not asked, "something was sent for a box without a session"
        page.keyboard.press("Escape")
        start.fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        expect(box).to_have_value("And then ")
        # In the session every way is open again, and the next new session is empty.
        page.set_input_files("#image-file", image)
        expect(pictures).to_have_count(1)
        page.click("#new-session-btn")
        expect(box).to_have_value("")
        expect(pictures).to_have_count(0)
        expect(quotes).to_have_count(0)
        browser.close()
    assert not problems, problems


def test_two_sessions_that_start_at_once_keep_apart():
    """The answer to the first start changes nothing in the box of the second one, whether it is good or bad."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        for first_works in (True, False):
            page, _, uploads, starts = meeting_desk(browser, problems)
            box, pictures = page.locator("#main-input"), page.locator("#composer-attachments .composer-att-item")
            page.click("#new-session-btn")
            page.set_input_files("#image-file", dict(name="a.png", mimeType="image/png", buffer=PNG_BYTES))
            page.wait_for(uploads).fulfill(json=a_picture())
            expect(pictures).to_have_count(1)
            box.press_sequentially("First")
            box.press("Enter")
            first = page.wait_for(starts)
            page.locator('.run-row[data-run-id="zephyr"]').click()
            page.click("#new-session-btn")
            box.fill("Second")
            box.press("Enter")
            second = page.wait_for(starts, 2)
            box.fill("More for the second")
            if first_works:
                first.fulfill(status=201, json=dict(ok=True, run_id="orion"))
            else:
                box.fill("")
                first.fulfill(status=500, json=dict(error="no disk space"))
                expect(page.locator(".toast.error")).to_contain_text("no disk space")
            page.wait_for_timeout(400)
            expect(page.locator("#timeline")).to_contain_text("Second")
            expect(box).to_have_value("More for the second" if first_works else "")
            second.fulfill(status=201, json=dict(ok=True, run_id="vega"))
            expect(page.locator(".run-title")).to_have_text("Vega")
            expect(box).to_have_value("More for the second" if first_works else "")
            expect(pictures).to_have_count(0)
            # The message that did not go out waits where it was written, with its picture.
            page.click("#new-session-btn")
            expect(box).to_have_value("" if first_works else "[image 1] First")
            expect(pictures).to_have_count(0 if first_works else 1)
            page.close()
        browser.close()
    assert not problems, problems


def test_a_message_waits_for_its_picture():
    """A picture that was chosen before the message goes out is part of it. One that never comes holds up nothing."""
    problems, image = [], dict(name="a.png", mimeType="image/png", buffer=PNG_BYTES)
    with sync_playwright() as p:
        browser = launch(p)
        page, _, uploads, starts = meeting_desk(browser, problems)
        box, pictures = page.locator("#main-input"), page.locator("#composer-attachments .composer-att-item")
        page.click("#new-session-btn")
        page.set_input_files("#image-file", image)
        late = page.wait_for(uploads)
        box.fill("What is this? ")
        box.press("Enter")
        expect(page.locator("#toast-host")).to_contain_text("The image is being attached")
        assert not starts
        late.fulfill(json=a_picture())
        expect(pictures).to_have_count(1)
        box.press("Enter")
        sent = page.wait_for(starts)
        assert "attachments/draft/a.png" in sent.request.post_data_json["prompt"], sent.request.post_data_json
        sent.fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        page.close()

        page, _, uploads, starts = meeting_desk(browser, problems)
        box, pictures = page.locator("#main-input"), page.locator("#composer-attachments .composer-att-item")
        page.clock.install()
        page.click("#new-session-btn")
        box.fill("Look")
        page.set_input_files("#image-file", image)
        stuck = page.wait_for(uploads)
        page.clock.run_for(31000)
        expect(page.locator(".toast.error")).to_have_text("The image took too long to load. Attach it again.")
        comes_too_late(page, stuck, json=a_picture())
        expect(pictures).to_have_count(0)
        expect(box).to_have_value("Look")
        box.press("Enter")
        page.wait_for(starts).fulfill(status=201, json=dict(ok=True, run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        browser.close()
    assert not problems, problems


def test_an_attachment_that_never_comes_holds_up_nothing():
    """The server does not answer: the person reads it, and the message box works again."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)

        def desk():
            page, asked, uploads, starts = meeting_desk(browser, problems)
            page.clock.install()
            return page, asked, uploads, starts, page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")

        def sent(page, starts):
            route = page.wait_for(starts)
            route.fulfill(status=201, json=dict(ok=True, run_id="vega"))
            return route.request.post_data_json["prompt"]

        # A meeting in a new session. The one behind it still gets its turn.
        page, asked, _, starts, box, quotes = desk()
        page.click("#new-session-btn")
        box.fill("Compare them")
        page.attach()
        page.attach()
        stuck = page.wait_for(asked)
        page.clock.run_for(29000)
        assert len(asked) == 1
        page.clock.run_for(2000)
        expect(page.locator(".toast.error")).to_contain_text("The meeting took too long to load. Attach it again.")
        page.wait_for(asked, 2).fulfill(json=a_meeting("The second one"))
        expect(quotes).to_have_count(1)
        comes_too_late(page, stuck, json=a_meeting())
        expect(quotes).to_have_count(1)
        box.press("Enter")
        prompt = sent(page, starts)
        assert "The second one" in prompt and "The words of the meeting" not in prompt, prompt
        page.close()

        # The message about a meeting: too slow.
        page, asked, _, starts, box, quotes = desk()
        page.summarize()
        stuck = page.wait_for(asked)
        page.clock.run_for(31000)
        expect(page.locator(".toast.error")).to_have_text("The meeting took too long to load. Attach it again. The message has no meeting yet.")
        comes_too_late(page, stuck, json=a_meeting())
        expect(quotes).to_have_count(0)
        page.attach()
        page.wait_for(asked, 2).fulfill(json=a_meeting())
        expect(quotes).to_have_count(1)
        box.press("Enter")
        sent(page, starts)
        page.close()

        # Whoever leaves that message gives the request up at once, and coming back asks again.
        page, asked, _, starts, box, quotes = desk()
        gone = []
        page.on("requestfailed", lambda request: gone.append(request.url))
        page.summarize()
        stuck = page.wait_for(asked)
        page.locator('.run-row[data-run-id="vega"]').click()
        expect(page.locator(".toast")).to_contain_text("The meeting was not attached, because you opened another chat first.")
        page.wait_for(gone)
        assert "/api/meetings/file" in gone[0], gone
        page.summarize()
        page.wait_for(asked, 2).fulfill(json=a_meeting())
        expect(quotes).to_have_count(1)
        comes_too_late(page, stuck, json=a_meeting())
        expect(quotes).to_have_count(1)
        box.press("Enter")
        sent(page, starts)
        page.close()

        browser.close()
    assert not problems, problems


def test_diff_notes():
    """Notes on lines of the diff: write, change, remove, reload, send, and code that changed meanwhile."""
    was, status, updated, follows = list(diff_review_files), runs[1]["status"], runs[1]["updated_at_ms"], []
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860})
        page.set_default_timeout(4000)
        keep_errors(page, problems)
        page.on("request", lambda r: follows.append(r.post_data_json["prompt"]) if r.url.endswith("/zephyr/follow") else None)
        page.route("**/*", respond)
        diff_review_files[:] = [price_diff(*PRICE), price_diff("-Old title", "+New title" + " and more" * 40, start=1, path="docs/web-ui.md")]
        runs[1]["status"] = "running"
        page.goto(PRIVATE_LINK)
        page.click("#tab-diff")
        foot, get = page.locator("#diff-notes"), page.locator
        notes, field, send = foot.locator("li"), foot.locator("#diff-note"), foot.get_by_role("button", name="Send to")
        row = lambda text: get("#diff-files").get_by_role("option").filter(has_text=text)
        expect(foot).to_contain_text("Choose a line")
        expect(field).to_have_count(0)
        expect(send).to_have_count(0)

        # Mouse: one line, then a range over both sides.
        row("let tax").click()
        expect(foot).to_contain_text("About src/price.rs, new line 12")
        expect(field).to_be_focused()
        field.fill("Read this from the settings")
        field.press("Enter")
        expect(notes).to_contain_text("src/price.rs, new line 12: Read this from the settings")
        expect(row("let tax")).to_be_focused()
        expect(row("let tax")).to_have_attribute("aria-description", "Has a note")
        row("rate = 1").click()
        row("rate = 2").click(modifiers=["Shift"])
        expect(foot).to_contain_text("old line 11 and new line 11")
        field.fill("Half a thou")
        # An update of the running session keeps the field, the caret and the words.
        diff_review_files[:] = [*diff_review_files, price_diff("+x", path="src/new.rs")]
        runs[1]["updated_at_ms"] += 1
        refresh(page)
        expect(get('.diff-file[data-path="src/new.rs"]')).to_be_visible()
        expect(field).to_be_focused()
        page.keyboard.type("ght")
        expect(field).to_have_value("Half a thought")
        # A reload keeps the notes and what is being written.
        page.reload()
        page.click("#tab-diff")
        expect(notes).to_have_count(1)
        expect(field).to_have_value("Half a thought")
        expect(foot).to_contain_text("old line 11 and new line 11")
        field.press("Escape")
        expect(field).to_have_count(0)
        expect(row("rate = 1")).to_be_focused()

        # Keyboard only: walk, extend, write.
        page.keyboard.press("ArrowUp")
        expect(row("fn price")).to_be_focused()
        page.keyboard.press("ArrowDown")
        page.keyboard.press("Shift+ArrowDown")
        page.keyboard.press("Shift+ArrowDown")
        page.keyboard.press("Shift+ArrowUp")
        expect(get('#diff-files [aria-selected="true"]')).to_have_count(2)
        page.keyboard.press("Enter")
        expect(field).to_be_focused()
        field.fill("Why did the rate change?")
        page.keyboard.press("Enter")
        row("New title").click()
        field.fill("Shorter")
        foot.get_by_role("button", name="Add note").click()
        expect(notes).to_have_count(3)

        # Change one, drop one.
        foot.get_by_role("button", name="Edit this note: Shorter").click()
        change = notes.nth(2).get_by_label("What should change?")
        expect(notes.nth(2)).to_contain_text("docs/web-ui.md, new line 1")
        expect(change).to_be_focused()
        change.fill("Something else")
        change.press("Escape")
        expect(notes.nth(2)).to_contain_text("Shorter")
        expect(foot.get_by_role("button", name="Edit this note: Shorter")).to_be_focused()
        page.keyboard.press("Enter")
        change.fill("Make the title shorter")
        change.press("Enter")
        expect(notes.nth(2)).to_contain_text("docs/web-ui.md, new line 1: Make the title shorter")
        foot.get_by_role("button", name="Remove this note: Read this").click()
        expect(notes).to_have_count(2)
        page.reload()
        page.click("#tab-diff")
        expect(notes).to_have_count(2)
        expect(notes.nth(1)).to_contain_text("Make the title shorter")

        # Another session has its own notes. Nothing here touches the message box.
        to_chat(page)
        page.fill("#main-input", "my unsent draft")
        get('.run-row[data-run-id="orion"]').click()
        expect(notes).to_have_count(0)
        get('.run-row[data-run-id="zephyr"]').click()
        page.click("#tab-diff")
        expect(notes).to_have_count(2)

        # Lines above moved the code: the note goes with it. Changed code is never taken for the old.
        diff_review_files[:] = [price_diff("+// one", "+// two", *PRICE), price_diff("-Old title", "+Newest title", start=1, path="docs/web-ui.md")]
        assert not follows
        press(send)
        window = get("#modal-box")
        expect(window).to_contain_text("The code of one note changed")
        expect(window).to_contain_text("+New title")
        expect(window).not_to_contain_text("rate")
        page.set_viewport_size(SMALLEST_WINDOW)
        for part in (window, foot):
            assert part.evaluate("n => n.scrollWidth <= n.clientWidth"), "cut off at the smallest window"
        page.set_viewport_size({"width": 1360, "height": 860})
        page.keyboard.press("Escape")
        expect(send).to_be_focused()
        expect(notes.nth(0)).to_contain_text("old line 11 and new line 13")
        expect(notes.nth(0)).not_to_contain_text("changed after")
        expect(notes.nth(1)).to_contain_text("This code changed after you wrote the note.")
        expect(row("Newest title")).not_to_have_class(re.compile("noted"))
        send.click()
        window.get_by_role("button", name="Send anyway").click()
        expect(notes).to_have_count(0)
        expect(page.locator(".toast").last).to_contain_text("Sent after the current step")

        # The session is busy: the message waits in the queue and the draft is untouched.
        assert not follows, follows
        to_chat(page)
        expect(get("#main-input")).to_have_value("my unsent draft")
        expect(get("#timeline .msg-user", has=get(".msg-wait"))).to_contain_text("Please change this file")
        runs[1]["status"] = "completed"
        with page.expect_request(lambda r: r.url.endswith("/zephyr/follow")):
            refresh(page)
        assert follows == ["""Please change this file: src/price.rs
- old line 11 and new line 13: Why did the rate change?
```diff
-    let rate = 1;
+    let rate = 2;
```

Please change this file: docs/web-ui.md
- new line 1 (this code changed after I wrote the note, it was as below): Make the title shorter
```diff
+New title""" + " and more" * 40 + """
```

Keep everything else in these files as it is, then check the result."""], follows[0]
        expect(get("#main-input")).to_have_value("my unsent draft")

        # The same text in two other places is not a place. A lost connection sends nothing.
        runs[1]["status"] = "completed"
        diff_review_files[:] = [price_diff("+a", "+}", "+b")]
        page.click("#tab-diff")
        refresh(page)
        row("}").click()
        field.fill("Close it")
        field.press("Enter")
        page.route("**/diff-review", lambda route: route.fulfill(status=500, json=dict(error="git is busy")))
        send.click()
        expect(page.locator(".toast").last).to_contain_text("your notes were not sent")
        expect(notes).to_have_count(1)
        page.unroute("**/diff-review")
        diff_review_files[:] = [price_diff("+a", "+c", "+}", "+d", "+}", "+b")]
        send.click()
        expect(window).to_contain_text("The code of one note changed")
        window.get_by_role("button", name="Go back").click()
        assert len(follows) == 1
        # Everything was undone: the note is still there to send or remove.
        diff_review_files[:] = []
        send.click()
        expect(window).to_contain_text("The code of one note changed")
        window.get_by_role("button", name="Go back").click()
        foot.get_by_role("button", name="Remove this note").click()
        expect(foot).to_be_hidden()
        assert page.evaluate("Object.keys(localStorage).filter(k => k.startsWith('dingo.diff.notes')).length") == 0
        browser.close()
    diff_review_files[:] = was
    runs[1].update(status=status, updated_at_ms=updated)
    forget_requests()
    assert not problems, problems


# Chromium does a turn of the wheel bit by bit, and a busy computer does any of it late.
STANDS_STILL = """async s => { for (let at, still = 0; still < 10; still = s.scrollTop === at ? still + 1 : 0) {
    at = s.scrollTop; await new Promise(requestAnimationFrame); } }"""


def drawn(page):
    """Waits until the page has drawn what changed. It puts a moved text back right before it draws, and a
    busy computer can need longer for that than any fixed time."""
    page.wait_for_timeout(60)
    page.evaluate("new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)))")


def comes_to_rest(page, read, good):
    """What `read` gives as soon as it is `good`, or what it still is after three seconds. News can reach a busy
    page late, and between them and the next drawing the text is not back in its place yet."""
    drawn(page)
    until = time.monotonic() + 3
    while not good(now := read()) and time.monotonic() < until:
        page.wait_for_timeout(50)
    return now


def test_chat_stays_at_the_end():
    """Whoever reads the end of a chat stays there, whoever has scrolled up is not moved."""
    was, saved = list(events), [dict(r) for r in runs]
    problems, more = [], []
    where = """id => { const s = document.getElementById(id);
        return [Math.round(s.scrollHeight - s.clientHeight + s.scrollTop), -Math.round(s.scrollTop)]; }"""
    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 700})
        page.set_default_timeout(4000)
        keep_errors(page, problems, ("error",))
        page.route("**/*", respond)
        page.route("**/zephyr/files", lambda route: route.fulfill(json=dict(files=run_files + more, more=0)))
        runs[1]["status"] = "completed"
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.wait_for_timeout(300)
        box, image = page.locator("#main-input"), dict(name="a.png", mimeType="image/png", buffer=b"\x89PNG\r\n\x1a\n0000")
        paste = "document.execCommand('insertText', false, 'a pasted line\\n'.repeat(5))"

        def result_line():
            more[:] = [dict(path="/work/dingo/shot.png", shown="shot.png", made=True, modified_ms=NOW, size=9, kind="image")]
            page.evaluate("document.getElementById('run-files').__sig = null")
            runs[1]["updated_at_ms"] += 1
            refresh(page)
            expect(page.locator("#run-proof summary")).to_be_visible()

        def answer():
            events.append(dict(seq=events[-1]["seq"] + 1, role="alpha", created_at_ms=NOW,
                               event=dict(type="text_delta", text="One more paragraph.\n\n" * 6)))
            runs[1]["updated_at_ms"] += 1
            refresh(page)
            expect(page.locator("#timeline")).to_contain_text("One more paragraph.")

        def status_changes():
            # One line leaves and another comes in the same frame: nobody has scrolled.
            for now in ("running", "verifying", "completed", "running", "completed"):
                runs[1].update(status=now, updated_at_ms=runs[1]["updated_at_ms"] + 1)
                refresh(page)
                page.wait_for_timeout(120)

        def other_page():
            # The browser opens the chat again where it was before the last lines came.
            for button in ("#tab-waiting", "#tab-diff"):
                page.click(button)
                expect(page.locator("#pane-chat")).to_be_hidden()
                status_changes()
                to_chat(page)
                page.wait_for_timeout(120)

        def writing_while_it_works():
            # The agent thinks, reads and answers while somebody writes one line after the other.
            for turn in range(6):
                for kind in (dict(type="thinking", text="I look at the next part. " * 9), dict(type="tool_call", name="read", input=dict(path="a.rs")),
                             dict(type="tool_result", name="read", output="ok")):
                    events.append(dict(seq=events[-1]["seq"] + 1, role="alpha", created_at_ms=NOW, event=kind))
                    runs[1].update(status="running", updated_at_ms=runs[1]["updated_at_ms"] + 1)
                    refresh(page)
                    box.press("Shift+Enter" if turn % 2 else "a")
                    page.wait_for_timeout(40)
            status_changes()

        # The size is the same again before anybody could have seen another one, but the browser has measured in between.
        same_height = """() => { const rows = [...document.querySelectorAll('#timeline > *')].slice(-3), list = rows[0].parentNode;
            rows.forEach(n => n.remove()); void document.getElementById('chat-scroll').scrollTop; list.append(...rows); }"""
        box_and_back = """() => { const s = document.getElementById('chat-scroll');
            for (const width of ['60%', '']) { s.style.maxHeight = width; void s.scrollTop; } }"""

        steps = [
            ("letters", lambda: box.press_sequentially("many letters in a row")),
            ("rows drawn again at the same height", lambda: page.evaluate(same_height)),
            ("a box that shrinks and grows back", lambda: page.evaluate(box_and_back)),
            ("writing while the agent works", writing_while_it_works),
            ("new lines", lambda: [box.press("Shift+Enter") for _ in range(3)]),
            ("a letter in a tall box", lambda: box.press_sequentially("x")),
            ("a pasted text", lambda: page.evaluate(paste)),
            ("a letter after that", lambda: box.press_sequentially("y")),
            ("a picture", lambda: (page.set_input_files("#image-file", image), expect(page.locator("#composer-attachments")).to_be_visible())),
            ("the picture removed", lambda: page.locator("#composer-attachments button[aria-label^=Remove]").first.click()),
            ("the result line", result_line),
            ("an answer", answer),
            ("the agent works and rests", status_changes),
            ("another page and back", other_page),
            ("an empty box", lambda: box.fill("")),
        ]
        box.focus()
        page.evaluate(WATCH_END, "chat-scroll")
        lost = {}
        for name, step in steps:
            page.evaluate("gaps.length = 0")
            step()
            page.wait_for_timeout(120)
            gap = page.evaluate("Math.max(...gaps)")
            if gap > 1:
                lost[name] = gap
        assert not lost, f"the end of the chat was out of sight, in pixels: {lost}"

        # Scrolled up by little or by much: the text under the eye stays where it is.
        for up in (30, "PageUp", 400):
            page.evaluate("document.getElementById('chat-scroll').scrollTop = 0")
            page.wait_for_timeout(60)
            if up == "PageUp":
                page.locator("#chat-scroll").evaluate("n => { n.tabIndex = -1; n.focus(); }")
                page.keyboard.press("PageUp")
            else:
                page.mouse.move(600, 300)
                page.mouse.wheel(0, -up)
            page.wait_for_timeout(400)
            top, gap = page.evaluate(where, "chat-scroll")
            assert gap > 4, gap
            page.evaluate(WATCH_PLACE, top)
            for name, step in [s for s in steps if s[1] not in (result_line, writing_while_it_works)]:
                step()
                now = comes_to_rest(page, lambda: page.evaluate(where, "chat-scroll")[0], lambda at: at == top)
                assert now == top, f"{name} moved the reader who had scrolled {up} from {top} to {now}"
                moved = page.evaluate("moved.splice(0)")
                assert not moved, f"{name} showed the reader who had scrolled {up} other places than {top}: {moved}"
            expect(page.locator("#jump-latest-btn")).to_be_visible()
        # The box changes its size while a scroll event is on its way, and nothing in view can be held on to.
        top = page.evaluate(where, "chat-scroll")[0]
        for height in ("60%", ""):
            page.evaluate("""height => { const s = document.getElementById('chat-scroll');
                document.elementFromPoint = () => null;
                s.scrollTop -= 1; s.dispatchEvent(new Event('scroll'));
                s.scrollTop += 1; s.dispatchEvent(new Event('scroll'));
                s.style.maxHeight = height; s.dispatchEvent(new Event('scroll')); delete document.elementFromPoint; }""", height)
            now = comes_to_rest(page, lambda: page.evaluate(where, "chat-scroll")[0], lambda at: abs(at - top) <= 1)
            assert abs(now - top) <= 1, f"a box of the height {height!r} moved the reader from {top} to {now}"
        # What grows above the reader does not push the text away either.
        line = page.evaluate_handle("""() => { const s = document.getElementById('chat-scroll').getBoundingClientRect();
            return [...document.querySelectorAll('#timeline .msg-body p')].find(n => n.getBoundingClientRect().top > s.top + 20); }""")
        before = line.evaluate("n => n.getBoundingClientRect().top")
        page.evaluate("document.querySelector('#timeline .msg-user .bubble').style.paddingBottom = '90px'")
        drawn(page)
        assert abs(line.evaluate("n => n.getBoundingClientRect().top") - before) <= 1
        page.click("#jump-latest-btn")
        drawn(page)
        assert page.evaluate(where, "chat-scroll")[1] <= 1
        expect(page.locator("#jump-latest-btn")).to_be_hidden()

        # A step that somebody opens stays under the pointer.
        head = page.locator("#timeline .row-head[aria-expanded=false]:visible").last
        head.scroll_into_view_if_needed()
        at = head.bounding_box()["y"]
        head.click()
        page.wait_for_timeout(450)
        opened = page.locator("#timeline .row-head[aria-expanded=true]:visible").last
        assert abs(opened.bounding_box()["y"] - at) <= 1

        # The same rule for the side agent.
        page.click("#toggle-right-btn")
        page.click("#panel-tab-agent")
        side = page.locator("#subagent-input")
        expect(page.locator("#subagent-timeline .msg").first).to_be_visible()
        page.wait_for_timeout(200)
        side.focus()
        page.evaluate(WATCH_END, "subagent-chat-scroll")
        for _ in range(4):
            side.press("Shift+Enter")
        side.press_sequentially("abc")
        page.wait_for_timeout(100)
        gaps = page.evaluate("gaps")
        assert max(gaps) <= 1, f"side agent: {gaps}"
        browser.close()
    events[:] = was
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_sent_message_has_its_place_at_once():
    """From the first frame after Enter a message is in the chat, once, and says what it waits for."""
    # The frames are counted from the key press. `spots` keeps where the bubble was in each of them.
    watch = """([list, text]) => { window.spots = null;
        addEventListener('keydown', e => { if (e.key === 'Enter' && !window.spots) window.spots = []; }, { capture: true });
        const seen = new ResizeObserver(() => { if (!window.spots) return;
            const all = [...document.querySelectorAll(list + ' .msg-user .bubble')].filter(n => n.textContent.includes(text));
            spots.push([all.length, all.length ? Math.round(all[0].getBoundingClientRect().top) : null]); });
        (function look() { seen.disconnect(); seen.observe(document.body); requestAnimationFrame(look); })(); }"""
    waiting = {"working": "Waits until Alpha finishes the current step", "checking": "Waits until the checks are done",
               "review": "Waits until the review is done"}
    text, problems = "Where did this go", []
    saved, count = [dict(r) for r in runs], len(events)
    with sync_playwright() as p:
        browser = launch(p)
        for case in ("idle", "working", "checking", "review", "picture", "new session", "side agent"):
            runs[0]["status"] = "completed" if case == "side agent" else "running"
            runs[1]["status"] = {"working": "running", "checking": "verifying", "review": "reviewing"}.get(case, "completed")
            held, recorded = [], []
            page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
            page.set_default_timeout(4000)
            keep_errors(page, problems)

            def handler(route):
                url = route.request.url
                path = url.split("?")[0]
                if route.request.method == "POST" and path.endswith(("/follow", "/steer", "/api/runs")):
                    return held.append(route)
                if path.endswith("/events"):
                    after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else -1
                    old = [] if "/fresh/" in path else events
                    return route.fulfill(json=dict(events=[e for e in old + recorded if e["seq"] > after], truncated=False))
                respond(route)

            page.route("**/*", handler)
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            box, chat = page.locator("#main-input"), "#timeline"
            if case == "side agent":
                page.click("#toggle-right-btn")
                page.click("#panel-tab-agent")
                box, chat = page.locator("#subagent-input"), "#subagent-timeline"
                expect(page.locator(chat + " .msg").first).to_be_visible()
            if case == "new session":
                page.click("#new-session-btn")
            if case == "picture":
                page.set_input_files("#image-file", dict(name="a.png", mimeType="image/png", buffer=b"\x89PNG\r\n\x1a\n0000"))
                expect(page.locator("#composer-attachments")).to_be_visible()
            page.wait_for_timeout(200)
            page.evaluate(watch, [chat, text])
            box.press_sequentially(text)
            box.press("Enter")
            page.wait_for_timeout(250)
            spots = page.evaluate("spots")
            assert spots[0][0] == 1, f"{case}: not in the first frame: {spots[:5]}"
            bubble = page.locator(chat + " .msg-user", has_text=text)
            expect(bubble).to_be_in_viewport(ratio=0.9)
            if case in waiting:
                expect(bubble.locator(".msg-wait")).to_have_text(waiting[case])
            else:
                expect(bubble.locator(".msg-wait")).to_have_count(0)
            expect(box).to_have_value("")
            # Typing goes on while the server has not answered.
            box.press_sequentially("next")

            # The answer, then the recorded event: one message, and it does not move.
            if case in ("checking", "review"):
                assert not held, "a message was sent into a check"
                runs[1]["status"] = "completed"
                refresh(page)
                page.wait_for_timeout(200)
            sent = held.pop()
            body = sent.request.post_data_json
            page.evaluate("spots.length = 0")
            if case == "new session":
                runs.insert(0, session("Fresh", body["prompt"], "running"))
                sent.fulfill(json=dict(run_id="fresh"))
                expect(page.locator(".run-title")).to_have_text("Fresh")
            else:
                sent.fulfill(json=dict(ok=True))
                target = next(r for r in runs if f"/runs/{r['id']}/" in sent.request.url)
                target.update(status="running", updated_at_ms=target["updated_at_ms"] + 1)
                page.wait_for_timeout(600)
                recorded.append(dict(seq=count + 1, role="user", created_at_ms=NOW,
                                     event=dict(type="text_delta", text=body.get("prompt") or body["body"])))
                refresh(page)
            expect(bubble.locator(".undo-text") if case != "side agent" else bubble).to_have_count(1)
            page.wait_for_timeout(300)
            spots = page.evaluate("spots")
            assert {n for n, _ in spots} == {1}, f"{case}: shown {sorted({n for n, _ in spots})} times"
            tops = [top for _, top in spots]
            assert max(tops) - min(tops) <= 1, f"{case}: it moved from {tops[0]}: {sorted(set(tops))}"
            expect(bubble.locator(".msg-wait")).to_have_count(0)
            expect(box).to_have_value("next")
            page.close()
            runs[:] = [dict(r) for r in saved]

        # The very first session, sent before the page knows of any: news of another one does not take its place.
        late, runs[:] = list(runs), []
        page = browser.new_page()
        page.route("**/*", respond)
        held = []
        page.route("**/api/runs", lambda route: held.append(route) if route.request.method == "POST" else respond(route))
        page.goto(PRIVATE_LINK)
        page.fill("#main-input", text)
        page.press("#main-input", "Enter")
        bubble = page.locator("#timeline .msg-user", has_text=text)
        expect(bubble).to_have_count(1)
        runs[:] = late
        refresh(page)
        page.wait_for_timeout(300)
        expect(bubble).to_be_visible()
        held.pop().fulfill(json=dict(run_id="vega"))
        expect(page.locator(".run-title")).to_have_text("Vega")
        page.close()

        # A session that cannot start gives the text back.
        page = browser.new_page()
        page.route("**/*", respond)
        page.route("**/api/runs", lambda route: route.fulfill(status=500, json=dict(error="no disk space")) if route.request.method == "POST" else respond(route))
        page.goto(PRIVATE_LINK)
        page.click("#new-session-btn")
        page.fill("#main-input", text)
        page.press("#main-input", "Enter")
        expect(page.locator("#toast-host")).to_contain_text("no disk space")
        expect(page.locator("#main-input")).to_have_value(text)
        expect(page.locator("#welcome-view")).to_be_visible()
        expect(page.locator("#timeline")).to_be_hidden()
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_edit_and_undo_in_the_chat():
    """A message is edited where it stands, goes at once while the agent works, and can be taken back."""
    question, picture = "What happens if the daemon restarts?", "Check this screen"
    saved, problems = [dict(r) for r in runs], []
    next(f for f in features if f["id"] == "leaving")["enabled"] = True
    runs[1]["status"] = "running"
    log, asked, changed, answers = list(events), [], [], []

    def add(role, **event):
        log.append(dict(seq=log[-1]["seq"] + 1, role=role, created_at_ms=NOW, event=event))

    def handler(route):
        url = route.request.url
        path, body = url.split("?")[0], route.request.post_data_json if route.request.method == "POST" else None
        if path.endswith("/zephyr/events"):
            after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else -1
            return route.fulfill(json=dict(events=[e for e in log if e["seq"] > after], truncated=False))
        if path.endswith("/changed-files"):
            return route.fulfill(json=dict(files=changed))
        if path.endswith(("/take-back", "/bring-back")):
            asked.append((path.rsplit("/", 1)[1], body))
            return answers.append(route)
        if path.endswith(("/cancel", "/follow", "/rewind")):
            asked.append((path.rsplit("/", 1)[1], body))
        respond(route)

    def answer_edit():
        """What the server does: the marker, and then the new turn."""
        body = asked[-1][1]
        add("system", type="completed", summary=f"[rewound before message {body['before_seq']}; files {'restored' if body['restore_files'] else 'kept'}]")
        marker = log[-1]["seq"]
        if "prompt" in body:
            add("user", type="text_delta", text=body["prompt"])
        runs[1]["updated_at_ms"] += 1
        # The page hears of the events before the answer, which waits until the new turn has begun.
        refresh(page)
        page.wait_for_timeout(200)
        answers.pop().fulfill(json=dict(ok=True, marker=None if body["restore_files"] else marker))
        return marker

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860})
        page.set_default_timeout(4000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        get = page.locator
        expect(get("#run-files button")).to_have_count(2)
        page.wait_for_timeout(200)
        users, box = get("#timeline .msg-user"), get("#timeline .change")
        said = users.all_inner_texts()
        edit = lambda text: (users.filter(has_text=text).hover(), users.filter(has_text=text).locator(".edit-text").click())

        # It stands where the message stood, and what comes after it is faded. There is no window.
        place = users.filter(has_text=question).bounding_box()["y"]
        get("#main-input").fill("Unrelated draft")
        edit(question)
        field = box.get_by_role("textbox", name="Message")
        expect(field).to_have_value(question)
        expect(field).to_be_focused()
        expect(get("#modal-box")).to_be_hidden()
        faded = "all => all.map(n => getComputedStyle(n).opacity !== '1')"
        assert get("#timeline > .change ~ *").evaluate_all(faded) and all(get("#timeline > .change ~ *").evaluate_all(faded))
        assert not any(get("#timeline > :has(~ .change)").evaluate_all(faded))
        # One calm line: no red, no bold, and nothing about files when there are none.
        note = box.locator(".change-note")
        expect(note).to_contain_text("Messages below this one leave the chat.")
        look = note.evaluate("""n => { const c = getComputedStyle(n), probe = document.createElement('i'); probe.style.color = 'var(--muted)';
            document.body.append(probe); const muted = getComputedStyle(probe).color; probe.remove(); return [c.color === muted, c.fontWeight]; }""")
        assert look == [True, "400"], look
        expect(box).not_to_contain_text("file")
        # News of the working agent does not move it.
        at = field.bounding_box()["y"]
        for text in ("I go on. " * 30, "And on. " * 30):
            add("alpha", type="text_delta", text=text + "\n\n")
            runs[1]["updated_at_ms"] += 1
            refresh(page)
            page.wait_for_timeout(120)
            assert abs(field.bounding_box()["y"] - at) <= 1, (at, field.bounding_box()["y"])
        page.keyboard.press("Escape")
        expect(box).to_have_count(0)
        assert users.all_inner_texts() == said and not asked
        expect(users.filter(has_text=question).locator(".edit-text")).to_be_focused()

        # Sent while the agent works: one request, no queue and no stop from here. The message stands there at once, and a line runs to it from the box it was edited in.
        edit(question)
        field.fill("Try a clean restart")
        edited_in = box.locator(".composer-card").bounding_box()
        field.press("Meta+Enter" if page.evaluate("navigator.platform").startswith("Mac") else "Control+Enter")
        starts = page.wait_for_function(LINE_STARTS).json_value()
        assert abs(starts[1] - edited_in["y"]) <= 1 and edited_in["x"] <= starts[0] <= edited_in["x"] + 30, (starts, edited_in)
        expect(users.last).to_contain_text("Try a clean restart")
        expect(get("#timeline")).not_to_contain_text(question)
        expect(get("#timeline")).not_to_contain_text("I go on.")
        assert [kind for kind, _ in asked] == ["take-back"], asked
        body = asked[0][1]
        assert body == dict(before_seq=6, seen_seq=log[-1]["seq"], own=[], restore_files=False, prompt="Try a clean restart", no_review=False), body
        # The server refuses: the text is still there, with the reason, and the chat is as it was.
        answers.pop().fulfill(status=409, json=dict(error="The agent did not stop in time, so the chat is unchanged. Try again in a moment."))
        expect(box.get_by_role("alert")).to_contain_text("did not stop in time")
        expect(field).to_have_value("Try a clean restart")
        expect(page.locator(".send-line, .landing")).to_have_count(0)
        expect(get("#timeline")).to_contain_text("I go on.")
        expect(users).to_have_count(len(said) - 1)
        box.get_by_role("button", name="Send").click()
        # The agent says one more thing before it stops.
        add("alpha", type="text_delta", text="My last words.")
        runs[1]["updated_at_ms"] += 1
        refresh(page)
        page.wait_for_timeout(150)
        expect(get("#timeline")).not_to_contain_text("My last words.")
        marker = answer_edit()
        expect(get("#timeline .rewind-marker")).to_contain_text("Files kept")
        page.wait_for_timeout(600)
        expect(users).to_have_count(2)
        expect(users.last).to_contain_text("Try a clean restart")
        expect(users.last.locator(".msg-wait")).to_have_count(0)
        expect(get("#main-input")).to_have_value("Unrelated draft")

        # Undo brings everything back, also in a page that is loaded later.
        get(".toast").get_by_role("button", name="Undo").click()
        page.wait_for_timeout(100)
        assert asked[-1] == ("bring-back", dict(marker=marker)), asked[-1]
        add("system", type="completed", summary=f"[brought back the messages of {marker}]")
        answers.pop().fulfill(json=dict(ok=True, marker=None))
        for _ in range(2):
            expect(users).to_have_count(len(said))
            expect(get("#timeline")).to_contain_text("My last words.")
            expect(get("#timeline")).not_to_contain_text("Try a clean restart")
            expect(get("#timeline .rewind-marker")).to_have_count(0)
            page.reload()

        # Refused in a long chat, which went to its end when the message was sent: it comes back into view.
        short = len(log)
        for _ in range(8):
            add("alpha", type="text_delta", text="And so on. " * 120 + "\n\n")
            add("user", type="text_delta", text="Go on")
        runs[1]["updated_at_ms"] += 1
        refresh(page)
        # Only the part of a chat that is in view is on the page.
        expect(users.filter(has_text=question)).to_have_count(0)
        get("#chat-scroll").hover()
        for _ in range(12):
            page.mouse.wheel(0, -1500)
            page.wait_for_timeout(60)
        edit(question)
        field.fill("Sent from far above")
        box.get_by_role("button", name="Send").click()
        expect(users.last).to_contain_text("Sent from far above")
        page.wait_for_timeout(700)
        answers.pop().fulfill(status=409, json=dict(error="The agent did not stop in time."))
        expect(box.get_by_role("alert")).to_be_in_viewport(ratio=1)
        expect(field).to_be_in_viewport(ratio=1)
        expect(field).to_have_value("Sent from far above")
        expect(field).to_be_focused()
        # It stays there while the agent goes on.
        add("alpha", type="text_delta", text="One more line.")
        runs[1]["updated_at_ms"] += 1
        refresh(page)
        page.wait_for_timeout(300)
        expect(field).to_be_in_viewport(ratio=1)
        page.keyboard.press("Escape")
        expect(box).to_have_count(0)

        # Refused while they do something else: it comes into view, and the keys still go where they went.
        main = get("#main-input")
        for far in (True, False):
            message = users.filter(has_text=question) if far else users.last
            for kind in ("edit", "undo"):
                for doing in ("typing", "typed and deleted", "dialog", "nothing"):
                    get("#chat-scroll").hover()
                    for _ in range(12):
                        page.mouse.wheel(0, -1500 if far else 1500)
                        page.wait_for_timeout(60)
                    main.fill("")
                    message.hover()
                    message.locator(f".{kind}-text").click()
                    if kind == "edit":
                        field.fill("Sent once")
                    box.get_by_role("button", name="Send" if kind == "edit" else "Undo", exact=True).click()
                    page.wait_for_timeout(500)
                    count = len(asked)
                    if doing == "typing":
                        page.keyboard.type("Next")
                    elif doing == "typed and deleted":
                        page.keyboard.type("N")
                        page.keyboard.press("Backspace")
                    elif doing == "dialog":
                        page.keyboard.press("Meta+f" if page.evaluate("navigator.platform").startswith("Mac") else "Control+f")
                        expect(page.get_by_role("searchbox", name="Search this conversation")).to_be_focused()
                    answers.pop().fulfill(status=409, json=dict(error="Not now"))
                    expect(box.get_by_role("alert")).to_be_in_viewport(ratio=1)
                    page.wait_for_timeout(200)
                    page.keyboard.type(" and on")
                    where = (far, kind, doing)
                    assert len(asked) == count, where
                    if doing == "typing":
                        expect(main).to_have_value("Next and on")
                    elif doing == "typed and deleted":
                        expect(main).to_have_value(" and on")
                    elif doing == "dialog":
                        expect(page.get_by_role("searchbox", name="Search this conversation")).to_have_value(" and on")
                        page.keyboard.press("Escape")
                        expect(get("#modal-box")).to_be_hidden()
                    elif kind == "edit":
                        expect(field).to_have_value("Sent once and on")
                    else:
                        expect(main).to_have_value(" and on")
                    box.get_by_role("button", name="Cancel").click()
                    expect(box).to_have_count(0)
        main.fill("Unrelated draft")
        del log[short:]
        page.reload()
        expect(users).to_have_count(len(said))

        # Refused while somebody looks at another session: the text waits where it was written, and is easy to find.
        edit(question)
        field.fill("Written with care")
        box.get_by_role("button", name="Send").click()
        page.wait_for_timeout(100)
        get('.run-row[data-run-id="vega"]').click()
        expect(get(".run-title")).to_have_text("Vega")
        answers.pop().fulfill(status=409, json=dict(error="The agent did not stop in time."))
        refused = get(".toast.error").last
        expect(refused).to_contain_text("Your edited message was not sent. The agent did not stop in time.")
        expect(box).to_have_count(0)
        refused.get_by_role("button", name="Show").click()
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(field).to_have_value("Written with care")
        expect(field).to_be_focused()
        expect(field).to_be_in_viewport(ratio=1)
        expect(box.get_by_role("alert")).to_contain_text("did not stop in time")
        # Each session has its own: one that is opened elsewhere does not take its place.
        get('.run-row[data-run-id="vega"]').click()
        expect(get(".run-title")).to_have_text("Vega")
        users.first.hover()
        users.first.locator(".edit-text").click()
        field.fill("Another thought")
        get('.run-row[data-run-id="zephyr"]').click()
        expect(field).to_have_value("Written with care")
        get('.run-row[data-run-id="vega"]').click()
        expect(field).to_have_value("Another thought")
        page.keyboard.press("Escape")
        expect(box).to_have_count(0)
        get('.run-row[data-run-id="zephyr"]').click()
        expect(field).to_have_value("Written with care")
        page.keyboard.press("Escape")
        expect(box).to_have_count(0)

        # A picture is a picture, and the path of the file is nowhere.
        edit(picture)
        expect(field).to_have_value(picture)
        expect(box.get_by_role("button", name="Remove Image 1")).to_be_visible()
        assert "attachments/" not in box.inner_text() + field.input_value()
        field.fill("Look here")
        box.get_by_role("button", name="Send").click()
        page.wait_for_timeout(100)
        assert asked[-1][1]["prompt"] == "[image: /Users/me/.local/share/dingo/attachments/zephyr/abc123.png] Look here", asked[-1]
        answers.pop().fulfill(status=409, json=dict(error="Not now"))
        expect(box.get_by_role("alert")).to_contain_text("Not now")
        page.keyboard.press("Escape")
        expect(box).to_have_count(0)

        # Files are offered only when there are some. An undo puts them back unless one says no, an edit only when one says yes.
        changed[:] = ["src/a.rs", "src/b.rs"]
        edit(question)
        files = box.get_by_role("button", name="Put back 2 files")
        expect(files).to_have_attribute("aria-pressed", "false")
        page.keyboard.press("Escape")
        users.filter(has_text=question).hover()
        users.filter(has_text=question).locator(".undo-text").click()
        expect(note).to_contain_text("This message and those below it leave the chat.")
        expect(files).to_have_attribute("aria-pressed", "true")
        assert all(get("#timeline > .change ~ *").evaluate_all(faded))
        for width in (1360, 900):
            page.set_viewport_size({"width": width, "height": 700})
            assert box.evaluate("n => n.scrollWidth <= n.clientWidth"), width
        page.set_viewport_size({"width": 1360, "height": 860})

        # The line can be sent away for good. Settings brings it back.
        note.get_by_role("button", name="Don't show again").click()
        expect(note).to_have_count(0)
        expect(files).to_be_visible()
        page.reload()
        expect(users).to_have_count(len(said))
        for button in (".edit-text", ".undo-text"):
            users.filter(has_text=question).hover()
            users.filter(has_text=question).locator(button).click()
            expect(files).to_be_visible()
            expect(note).to_have_count(0)
            page.keyboard.press("Escape")
        open_settings(page)
        page.click("#settings-nav-features")
        expect(get("#feature-leaving")).to_have_attribute("aria-pressed", "false")
        get("#feature-leaving").click()
        expect(get("#feature-leaving")).to_have_attribute("aria-pressed", "true")
        page.keyboard.press("Escape")
        expect(get("#settings-page")).to_be_hidden()
        users.filter(has_text=question).hover()
        users.filter(has_text=question).locator(".undo-text").click()
        expect(note).to_be_visible()

        # Undone with its files: the way back would need the files too, so none is offered.
        box.get_by_role("button", name="Undo", exact=True).click()
        page.wait_for_timeout(100)
        assert asked[-1][1] == dict(before_seq=6, seen_seq=log[-1]["seq"], own=[], restore_files=True), asked[-1]
        answer_edit()
        expect(get("#timeline .rewind-marker")).to_contain_text("Files restored")
        expect(users).to_have_count(1)
        expect(get(".toast").last).to_contain_text("files put back")
        expect(get(".toast").last.get_by_role("button")).to_have_count(0)
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def long_chat(turns, seq):
    """Events of a chat that has gone on for a day: a question, and four rounds of thought, steps and answer."""
    made = []

    def add(role, **event):
        made.append(dict(seq=seq + len(made) + 1, role=role, event=event, created_at_ms=NOW - 80_000_000 + len(made) * 1000))

    for i in range(turns):
        add("user", type="text_delta", text=f"Question {i}: what does part {i} do?")
        for j in range(4):
            add("alpha", type="thinking", text=f"I look at step {j} of part {i}. " * 6)
            for c in range(3):
                add("alpha", type="tool_call", name="read", input=dict(path=f"src/part{i}_{c}.rs"))
                add("alpha", type="tool_result", name="read", output="fn main() {}\n" * 20)
            add("alpha", type="text_delta", text=f"**Finding {j}** of part {i}.\n\n- one\n- two with `code`\n- three\n\n```rust\nfn part{i}() {{ {j} }}\n```\n\nIt grows by a line.")
    return made


# How many ms of a second the page is busy while nobody touches it.
BUSY = """ms => new Promise(done => { const c = new MessageChannel(); let last = performance.now(), busy = 0; const end = last + ms;
    c.port1.onmessage = () => { const now = performance.now(); if (now - last > 1) busy += now - last; last = now;
        if (now < end) c.port2.postMessage(0); else done(busy * 1000 / ms); };
    c.port2.postMessage(0); })"""


def test_long_chat():
    """A chat of a whole day costs no more than a short one, and nothing in it is lost."""
    saved, problems, page_size = [dict(r) for r in runs], [], 700
    runs[1]["status"] = "running"
    chat, asked = [], []

    def handler(route):
        url = route.request.url
        if not url.split("?")[0].endswith("/zephyr/events"):
            return respond(route)
        seq = lambda name: int(url.split(name + "=")[1].split("&")[0])
        found = [e for e in chat if (e["seq"] > seq("after") if "after=" in url else e["seq"] < seq("before") if "before=" in url else True)]
        if "before=" in url:
            asked.append(seq("before"))
        kept = found if "after=" in url else found[-page_size:]
        route.fulfill(json=dict(events=kept, truncated=len(kept) < len(found)))

    def say(text):
        chat.append(dict(seq=chat[-1]["seq"] + 1, role="alpha", created_at_ms=NOW, event=dict(type="text_delta", text=text)))
        runs[1]["updated_at_ms"] += 1

    with sync_playwright() as p:
        browser = launch(p)
        def cost(turns):
            """How many nodes the page of a chat has, and how busy it is when nobody touches it."""
            nonlocal page_size
            chat[:] = long_chat(turns, 0)
            page = browser.new_page(viewport={"width": 1360, "height": 860})
            page.set_default_timeout(5000)
            keep_errors(page, problems)
            page.route("**/*", handler)
            page_size, before = 10_000, page_size
            page.goto(PRIVATE_LINK)
            expect(page.locator("#timeline")).to_contain_text(f"Finding 3 of part {turns - 1}")
            page.wait_for_timeout(700)
            page_size = before
            nodes = page.evaluate("document.querySelectorAll('#timeline *').length")
            busy = min(page.evaluate(BUSY, 700) for _ in range(3))
            page.close()
            return nodes, busy

        # Another program can take the computer for a moment, but not each time for the long chat only.
        rounds = []
        for _ in range(4):
            (few, idle), (many, long_idle) = cost(10), cost(100)
            rounds.append((idle, long_idle))
            assert many <= few * 1.2 + 50, f"the page grows with the chat: {few} and {many} nodes"
            if long_idle <= idle * 1.6 + 60:
                break
        else:
            raise AssertionError(f"a long chat keeps the page busy: {rounds}")

        page = browser.new_page(viewport={"width": 1360, "height": 860})
        page.set_default_timeout(5000)
        keep_errors(page, problems, ("error",))
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        get, scroller = page.locator, page.locator("#chat-scroll")
        expect(get("#timeline")).to_contain_text("Finding 3 of part 99")
        assert not asked, "older pages are loaded although nobody looks at them"
        # The first text in view, and where it stands.
        eye = """() => { const s = document.getElementById('chat-scroll').getBoundingClientRect();
            const n = [...document.querySelectorAll('#timeline :is(.msg-body p, .msg-body li)')].find(n => n.getBoundingClientRect().top > s.top + 150);
            window.eye = n || window.eye; return n ? [n.textContent, Math.round(n.getBoundingClientRect().top)] : null; }"""
        same = "() => [window.eye.isConnected && window.eye.textContent, Math.round(window.eye.getBoundingClientRect().top)]"

        # A step that is unfolded, and then left behind.
        page.mouse.move(700, 400)
        page.mouse.wheel(0, -700)
        page.wait_for_timeout(200)
        fold = get("#timeline .activity > .row-head[aria-expanded=false]").first
        fold.click()
        opened = get("#timeline .activity > .row-head[aria-expanded=true]")
        expect(opened).to_have_count(1)
        page.wait_for_timeout(450)

        # Who selects text and turns the wheel meanwhile gets on. WebKit can tell of the selection before the scroll.
        went = scroller.evaluate("""async s => { const from = s.scrollTop;
            s.scrollTop -= 600; document.getSelection().selectAllChildren(document.querySelector('#timeline .msg-body p'));
            document.dispatchEvent(new Event('selectionchange'));
            for (let i = 0; i < 6; i++) await new Promise(requestAnimationFrame);
            document.getSelection().removeAllRanges(); const by = from - s.scrollTop; s.scrollTop = from; return by; }""")
        assert went > 500, f"the chat went back while somebody selected text: {went} instead of 600"
        page.wait_for_timeout(200)

        # Words that somebody selects up here can be quoted, although lines arrive at the end.
        select_quote_text(get("#timeline .msg-assistant .msg-body").first, "Finding")
        expect(get("#quote-fab")).to_be_visible()
        say("One more line. " * 20)
        refresh(page)
        page.wait_for_timeout(300)
        expect(get("#quote-fab")).to_be_visible()
        page.mouse.wheel(0, -60)
        expect(get("#quote-fab")).to_be_hidden()
        page.evaluate("getSelection().removeAllRanges()")

        # All the way up in big and small steps: there is always text, and it stands still when nobody scrolls.
        for step in (1500, 90, 6000, 400, 9000):
            page.mouse.wheel(0, -step)
            page.wait_for_timeout(250)
            scroller.evaluate(STANDS_STILL)
            seen = page.evaluate(eye)
            assert seen, f"nothing in view after {step}"
            say("News for the end. " * 20)
            refresh(page)
            page.wait_for_timeout(250)
            stays = lambda now: now[0] == seen[0] and abs(now[1] - seen[1]) <= 1
            now = comes_to_rest(page, lambda: page.evaluate(same), stays)
            assert stays(now), (step, seen, now)
        give_up = time.monotonic() + 40
        while time.monotonic() < give_up and not get("#timeline .msg-user", has_text="Make queued messages survive").count():
            page.mouse.wheel(0, -9000)
            page.wait_for_timeout(60)
        expect(get("#timeline > .msg-user").first).to_contain_text("Make queued messages survive a reconnect.")
        expect(get("#timeline")).to_contain_text("Question 0:")
        expect(get("#events-truncated-banner")).to_have_count(0)
        assert asked == sorted(set(asked), reverse=True), f"a page was loaded twice: {asked}"
        assert page.evaluate("document.querySelectorAll('#timeline *').length") <= many * 1.5

        # Chromium can still have a turn of the wheel to do, which would come after the button.
        scroller.evaluate(STANDS_STILL)
        page.click("#jump-latest-btn")
        expect(get("#timeline")).to_contain_text("News for the end.")
        assert scroller.evaluate("s => s.scrollTop") == 0
        page.mouse.move(700, 400)
        page.mouse.wheel(0, -1200)
        page.wait_for_timeout(200)
        for _ in range(12):
            if opened.count():
                break
            page.mouse.wheel(0, -400)
            page.wait_for_timeout(80)
        expect(opened).to_have_count(1)

        # The search looks through the whole session, also what is not on the page, and goes there.
        page.reload()
        expect(get("#timeline")).to_contain_text("News for the end.")
        page.keyboard.press("Meta+f" if page.evaluate("navigator.platform").startswith("Mac") else "Control+f")
        page.get_by_role("searchbox", name="Search this conversation").fill("what does part 7 do")
        found = get("#modal-box .message-result")
        expect(found).to_have_count(1)
        found.click()
        target = get("#timeline .msg-user", has_text="Question 7:")
        expect(target).to_be_in_viewport(ratio=1)
        expect(target).to_be_focused()
        at = target.bounding_box()["y"]
        page.wait_for_timeout(500)
        assert abs(target.bounding_box()["y"] - at) <= 1

        # What is selected can be copied, however far apart its ends are.
        page.evaluate("""() => { const from = document.querySelector('#timeline [data-seq] .msg-body'); getSelection().setPosition(from, 0); }""")
        first = page.evaluate("getSelection().anchorNode.textContent")
        page.mouse.move(700, 400)
        for _ in range(6):
            page.mouse.wheel(0, 1500)
            page.wait_for_timeout(80)
            page.evaluate("""() => { const all = document.querySelectorAll('#timeline .msg-user .msg-body'), last = all[all.length - 1];
                getSelection().extend(last, last.childNodes.length); }""")
        page.wait_for_timeout(200)
        text = page.evaluate("getSelection().toString()")
        parts = [int(n) for n in re.findall(r"Question (\d+):", text)]
        assert first in text and len(parts) >= 4 and parts == list(range(parts[0], parts[-1] + 1)), (first, parts)
        page.evaluate("getSelection().removeAllRanges()")

        # A message that is being edited keeps its text while somebody looks elsewhere.
        mine = get("#timeline .msg-user").last
        mine.hover()
        mine.locator(".edit-text").click()
        field = get("#timeline .change").get_by_role("textbox", name="Message")
        field.fill("Half a thought")
        page.click("#jump-latest-btn")
        page.wait_for_timeout(200)
        expect(field).to_have_value("Half a thought")
        assert scroller.evaluate("s => s.scrollTop") == 0
        # And whoever went to the end of the chat stays there.
        for _ in range(2):
            say("Still at the end. " * 20)
            refresh(page)
            page.wait_for_timeout(250)
        assert scroller.evaluate("s => s.scrollTop") == 0

        # Sent. The page forgets old events while the agent goes on for hours, also the one that says
        # what was taken back. The chat never goes empty.
        field.fill("A whole thought")
        def take_back(route):
            body = route.request.post_data_json
            chat.append(dict(seq=chat[-1]["seq"] + 1, role="system", created_at_ms=NOW, event=dict(
                type="completed", summary=f"[rewound before message {body['before_seq']}; files kept]")))
            chat.append(dict(seq=chat[-1]["seq"] + 1, role="user", created_at_ms=NOW, event=dict(type="text_delta", text=body["prompt"])))
            runs[1]["updated_at_ms"] += 1
            route.fulfill(json=dict(ok=True, marker=chat[-2]["seq"]))
        page.route("**/zephyr/take-back", take_back)
        get("#timeline .change").get_by_role("button", name="Send").click()
        expect(get("#timeline .rewind-marker")).to_have_count(1)
        for _ in range(4):
            chat.extend(long_chat(30, chat[-1]["seq"]))
            say("One more round.")
            refresh(page)
            expect(get("#timeline")).to_contain_text("One more round.")
        page.evaluate("""() => { window.least = 1e9; (function look() {
            window.least = Math.min(window.least, document.querySelectorAll('#timeline .msg-body').length); requestAnimationFrame(look); })(); }""")
        for i in range(3):
            say(f"The last line, {i}.")
            refresh(page)
            expect(get("#timeline")).to_contain_text(f"The last line, {i}.")
            page.wait_for_timeout(150)
        assert page.evaluate("least") > 0, "the chat went empty for a moment"
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_a_chat_comes_to_rest_wherever_somebody_stops():
    """What is on the page depends on the place alone, so filling ends, also with messages of very different heights."""
    saved, problems, chat = [dict(r) for r in runs], [], []
    runs[1]["status"] = "completed"

    def add(role, kind, text):
        chat.append(dict(seq=len(chat) + 1, role=role, created_at_ms=NOW, event=dict(type=kind, text=text)))

    for i in range(36):
        add("user", "text_delta", f"Question {i}. " + "More words. " * (0, 90, 0, 30)[i % 4])
        for j in range((1, 5, 2)[i % 3]):
            add("alpha", "thinking", "I look at it. " * 9)
            add("alpha", "text_delta", "\n\n".join(["A line of an answer. " * (1, 40, 8, 1, 8)[(i + j) % 5]] * (1, 12, 3, 3)[(i + 3 * j) % 4]))

    def handler(route):
        url = route.request.url
        if not url.split("?")[0].endswith("/zephyr/events"):
            return respond(route)
        after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else -1
        route.fulfill(json=dict(events=[e for e in chat if e["seq"] > after], truncated=False))

    # Brings the end of a message to the edge of what is on the page, and passes it in small steps. A
    # message there must not come because it is away, and go because it is there.
    restless = """async () => {
        const s = document.getElementById('chat-scroll'), list = document.getElementById('timeline'), found = [];
        let swaps = 0;
        new MutationObserver(() => swaps++).observe(list, { childList: true, subtree: true });
        const rests = async () => {
            for (let tries = 0; tries < 20; tries++) {
                const at = s.scrollTop;
                swaps = 0;
                for (let n = 0; n < 5; n++) await new Promise(requestAnimationFrame);
                if (!swaps && s.scrollTop === at) return true;
            }
            return false; };
        const edge = s.getBoundingClientRect().bottom + NEAR;
        for (let up = 3000; up < s.scrollHeight - s.clientHeight - 3000; up += 5200) {
            s.scrollTop = -up;
            await rests();
            const ends = [...list.querySelectorAll(':scope > :not(.chat-gap)')].map(n => n.getBoundingClientRect().bottom - edge);
            s.scrollTop += ends.sort((a, b) => Math.abs(a) - Math.abs(b))[0] - 44;
            for (let step = 0; step < 22; step++) {
                s.scrollTop += 4;
                if (await rests()) continue;
                found.push(s.scrollTop);
                break;
            }
        }
        return found; }""".replace("NEAR", re.search(r"var NEAR = (\d+);", HTML.read_text())[1])
    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860})
        page.set_default_timeout(5000)
        keep_errors(page, problems, ("error",))
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#timeline")).to_contain_text("Question 35")
        page.wait_for_timeout(300)
        found = page.evaluate(restless)
        assert not found, f"the chat goes on filling while nobody touches it, at {found}"
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


# Where the line of a sent message begins, on the page.
LINE_STARTS = """() => { const path = document.querySelector('.send-line path'); if (!path) return null;
    const zero = path.ownerSVGElement.getBoundingClientRect(), at = path.getPointAtLength(0); return [at.x + zero.left, at.y + zero.top]; }"""


def test_a_line_draws_the_sent_message():
    """A line runs from the message box to the place of the message and draws it there. The message is in the chat all the time."""
    # One entry per painted frame: the box around both lines, how far the front has come, and the message.
    watch = """(n) => { window.path = null; const again = window.box; window.box = n; if (again) return;
        addEventListener('keydown', e => { if (e.key === 'Enter' && !window.path) { window.path = []; window.t0 = performance.now(); } }, { capture: true });
        const side = r => [r.left, r.top, r.right, r.bottom].map(v => Math.round(v * 10) / 10);
        const seen = new ResizeObserver(() => { if (!window.path) return;
            const line = document.querySelector('.send-line'), lines = line ? [...line.querySelectorAll('path')] : [];
            const all = [...document.querySelectorAll(box.closest('main') ? '#timeline .msg-user' : '#subagent-timeline .msg-user')], message = all.pop();
            const zero = line && line.getBoundingClientRect();
            const dash = lines.length && (lines[0].getAttribute('stroke-dasharray') || '').split(/[ ,]+/).map(Number);
            path.push({ at: performance.now() - t0, line: !!line,
                lines: lines.map(n => { const r = n.getBBox(); return [r.x + zero.left, r.y + zero.top, r.x + r.width + zero.left, r.y + r.height + zero.top]; }),
                front: dash ? dash.slice(0, -1).reduce((a, b) => a + b, 0) / lines[0].getTotalLength() : null,
                place: side(message.querySelector('.bubble').getBoundingClientRect()), card: side(box.closest('.composer-card').getBoundingClientRect()),
                text: message.innerText, hidden: message.matches('.landing'), look: Number(getComputedStyle(message.querySelector('.bubble')).opacity) }); });
        (function look() { seen.disconnect(); seen.observe(document.body); requestAnimationFrame(look); })(); }"""
    quiet = ".send-line, .landing"
    near = lambda a, b: all(abs(x - y) <= 1.5 for x, y in zip(a, b))
    saved, problems, day = [dict(r) for r in runs], [], list(events)
    runs[1]["status"] = "verifying"
    with sync_playwright() as p:
        browser = launch(p)

        def chat(width=1360, theme="dark", **context):
            page = browser.new_page(viewport={"width": width, "height": 760}, **context)
            page.set_default_timeout(4000)
            keep_errors(page, problems)
            page.add_init_script(f"localStorage.setItem('dingo.theme', '{theme}')")
            page.route("**/*", respond)
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            page.wait_for_timeout(300)
            return page, page.locator("#main-input"), page.locator("#timeline .msg-user", has=page.locator(".msg-wait"))

        def follow(page, box, text):
            box.evaluate("(n, watch) => eval('(' + watch + ')')(n)", watch)
            box.fill(text)
            box.press("Enter")
            page.wait_for_timeout(1900)
            return page.evaluate("path")

        def check(path, text):
            """The way of a short message: from the box, around its place, and gone."""
            assert path[0]["hidden"] and text in path[0]["text"], path[0]
            drawn = [f for f in path if f["lines"]]
            for f in drawn:
                box, place, both = f["card"], f["place"], f["lines"]
                assert len(both) == 2 and all(near([one[3]], [box[1]]) and near([one[0]], [min(box[0] + 20, place[0])]) for one in both), f
                assert near([min(one[1] for one in both)], [place[1]]) and near([max(one[2] for one in both)], [max(box[2] - 20, place[2])]), f
            # The place is taken once and nothing in the chat moves meanwhile.
            assert all(near(f["place"], path[0]["place"]) for f in path), path
            # The words come when the outline is nearly there, and the line goes.
            shown = next(f["at"] for f in path if not f["hidden"])
            # Counted from the first frame, because a slow computer takes a while to get there.
            began, line = path[0]["at"], [f["at"] for f in path if f["line"]]
            assert 400 <= shown and line[-1] - began <= 1500 and not path[-1]["line"], (began, shown, line[-1])
            fronts = [round(f["front"], 4) for f in drawn if f["front"] is not None]
            # A slow computer may not draw the last piece, which is no longer than the one before it.
            assert fronts == sorted(fronts) and 2 * fronts[-1] - fronts[-2] >= .99, fronts
            assert len(fronts) >= 8 and max(b - a for a, b in zip(fronts, fronts[1:])) < .5, fronts
            assert path[-1]["look"] == 1

        for width, theme in ((1360, "dark"), (768, "light"), (320, "dark")):
            page, box, sent = chat(width, theme)
            check(follow(page, box, "The first one"), "The first one")
            # Nothing is left behind that runs.
            expect(page.locator(quiet)).to_have_count(0)
            assert not sent.evaluate("n => n.getAnimations({ subtree: true }).length")
            page.close()

        # Beside an open side panel, and to the agent in it.
        page, box, sent = chat()
        page.click("#toggle-right-btn")
        page.click("#panel-tab-agent")
        expect(page.locator("#subagent-timeline .msg").first).to_be_visible()
        page.wait_for_timeout(300)
        check(follow(page, box, "Beside the panel"), "Beside the panel")
        check(follow(page, page.locator("#subagent-input"), "To the side agent"), "To the side agent")
        page.close()

        # The first message of a new session, before the session exists.
        page, box, sent = chat()
        held = []
        page.route("**/api/runs", lambda route: held.append(route) if route.request.method == "POST" else respond(route))
        page.click("#new-session-btn")
        page.wait_for_timeout(300)
        path = follow(page, box, "A fresh start")
        assert path[0]["hidden"] and any(f["line"] for f in path) and not path[-1]["hidden"] and path[-1]["look"] == 1
        expect(page.locator(quiet)).to_have_count(0)
        held.pop().abort()
        page.close()

        # A chat of a whole day takes a moment to draw, and that moment is not taken from the way.
        events.extend(long_chat(60, events[-1]["seq"]))
        page, box, sent = chat()
        check(follow(page, box, "The first one"), "The first one")
        page.close()
        events[:] = day

        # A message taller than the chat stays open below, and the line leaves the message box alone.
        page, box, sent = chat()
        path = follow(page, box, "\n".join(f"line {i}" for i in range(60)))
        for f in (f for f in path if f["lines"]):
            assert len(f["lines"]) == 1 and near([f["lines"][0][1], f["lines"][0][3]], [f["place"][1], f["card"][1]]), f
        assert path[-1]["look"] == 1
        page.close()

        # A picture in the message.
        page, box, sent = chat()
        page.set_input_files("#image-file", dict(name="a.png", mimeType="image/png", buffer=b"\x89PNG\r\n\x1a\n0000"))
        expect(page.locator("#composer-attachments")).to_be_visible()
        path = follow(page, box, box.input_value() + " Look at this")
        assert path[0]["hidden"] and any(f["lines"] for f in path) and path[-1]["look"] == 1

        # A second message does not wait for the first, and typing goes on at once.
        for text in ("two", "three"):
            box.press_sequentially(text)
            box.press("Enter")
        box.press_sequentially("more")
        assert page.locator(".send-line").count() == 2
        expect(box).to_have_value("more")
        expect(page.locator(quiet)).to_have_count(0)
        expect(sent).to_have_count(3)
        box.fill("")

        # Somebody scrolls while it runs: the line keeps to its message, or gives way when that is out of sight.
        slow = "() => { const next = requestAnimationFrame; window.requestAnimationFrame = f => window.held ? held.push(f) : next(f); }"
        page.evaluate(slow)
        box.fill("Scrolled away")
        box.press("Enter")
        page.wait_for_function("document.querySelector('.send-line path')")
        page.evaluate("window.held = []")
        # The frame that was asked for before still comes, and asks for the next one.
        page.wait_for_function("held.length", polling=50)
        step = "() => { const now = held; window.held = []; now.forEach(f => f(performance.now())); }"
        page.evaluate("document.getElementById('chat-scroll').scrollTop = -60")
        page.evaluate(step)
        top, line = page.evaluate("""() => [[...document.querySelectorAll('#timeline .msg-user .bubble')].pop().getBoundingClientRect().top,
            Math.min(...[...document.querySelectorAll('.send-line path')].map(n => n.getBoundingClientRect().top))]""")
        assert abs(top - line) <= 2, (top, line)
        page.evaluate("document.getElementById('chat-scroll').scrollTop = -1e6")
        page.evaluate(step)
        expect(page.locator(quiet)).to_have_count(0)
        page.evaluate("() => { const now = held; window.held = null; now.forEach(f => requestAnimationFrame(f)); }")

        # Somebody who reads further up goes to the end, where the message is.
        expect(page.locator("#jump-latest-btn")).to_be_visible()
        box.fill("From above")
        box.press("Enter")
        expect(page.locator(quiet)).to_have_count(0)
        expect(sent.last).to_be_in_viewport(ratio=1)
        expect(page.locator("#jump-latest-btn")).to_be_hidden()

        # A tall question under the chat does not hide it.
        page.evaluate("""() => { const tall = document.getElementById('run-files'); tall.style.paddingBottom = '700px'; }""")
        box.fill("Above a question")
        box.press("Enter")
        expect(page.locator(quiet)).to_have_count(0)
        expect(sent.last).to_be_in_viewport(ratio=1)

        # Another session is opened meanwhile: nothing there is hidden.
        box.fill("And away")
        box.press("Enter")
        page.locator("#run-list").get_by_text("Vega", exact=True).click()
        page.wait_for_timeout(100)
        expect(page.locator(quiet)).to_have_count(0)
        page.close()

        # A window that goes to the background, one that gets no more frames, and one that was there before.
        hide = "Object.defineProperty(document, 'hidden', { get: () => true, configurable: true })"
        page, box, sent = chat()
        box.fill("Seen at first")
        box.press("Enter")
        assert page.locator(".landing").count() == 1
        page.evaluate(hide + "; document.dispatchEvent(new Event('visibilitychange'))")
        assert page.locator(quiet).count() == 0
        box.fill("Unseen")
        box.press("Enter")
        assert page.locator(quiet).count() == 0
        page.evaluate("() => { delete document.hidden; window.requestAnimationFrame = () => 0; }")
        box.fill("No frames")
        box.press("Enter")
        assert page.locator(".landing").count() == 1
        expect(page.locator(quiet)).to_have_count(0)
        expect(sent).to_have_count(3)
        page.close()

        page, box, sent = chat(reduced_motion="reduce")
        box.fill("Without motion")
        box.press("Enter")
        assert page.locator(quiet).count() == 0
        expect(sent).to_be_in_viewport(ratio=1)

        # The color of the line is the accent as every theme can read it.
        assert page.evaluate("""() => { const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
            svg.setAttribute('class', 'send-line'); svg.append(document.createElementNS(svg.namespaceURI, 'path')); document.body.append(svg);
            const probe = document.createElement('i'); probe.style.color = 'var(--accent-text)'; document.body.append(probe);
            return getComputedStyle(svg.firstChild).stroke === getComputedStyle(probe).color; }""")
        browser.close()
    events[:] = day
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_an_assumed_question_leaves_the_chat_when_the_user_writes_on():
    """Only a message written after the question counts, and it is no answer: the question stays under "Needs you"."""
    saved, count, problems = [dict(r) for r in runs], len(events), []
    clock = lambda: int(time.time() * 1000)
    recorded, follows, held_follows, held_lists = [], [], [], []
    hold = dict(follow=False, lists=False)

    def ask(id, status):
        time.sleep(.01)
        body = dict(title=f"Which language, {id}?", recommended="en", reversible=True, options=[
            dict(id="en", label="English"), dict(id="tr", label="Turkish")])
        waiting_decisions.append(dict(decision(id, "question", body, status), run_id="zephyr", created_ms=clock()))
        time.sleep(.01)

    def record(role, text, written):
        recorded.append(dict(seq=count + 1 + len(recorded), role=role, created_at_ms=clock(),
                             written=written, event=dict(type="text_delta", text=text)))

    def said_since(asked):
        """As the store works it out from the events."""
        return any(e["role"] == "user" and e["written"] > asked["created_ms"] for e in recorded)

    def handler(route):
        url = route.request.url
        path = url.split("?")[0]
        if path.endswith("/zephyr/follow"):
            body = route.request.post_data_json
            follows.append(body)
            if hold["follow"]:
                return held_follows.append(route)
            record("user", body["prompt"], clock() - body.get("waited_ms", 0))
        if path.endswith("/api/status"):
            for one in waiting_decisions:
                if one["status"] == "assumed":
                    one["said_since"] = said_since(one)
            if hold["lists"]:
                return held_lists.append((route, [dict(one) for one in waiting_decisions]))
        if path.endswith("/zephyr/events"):
            after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else -1
            return route.fulfill(json=dict(events=[e for e in events + recorded if e["seq"] > after], truncated=False))
        respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(5000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator(".run-title")).to_have_text("Zephyr")
        card = lambda id: page.locator(f'#run-decisions .decision[data-decision="{id}"]')

        def news(**change):
            runs[1].update(updated_at_ms=runs[1]["updated_at_ms"] + 1, **change)
            with page.expect_response(lambda r: r.url.endswith("/api/status")):
                refresh(page)
            page.wait_for_timeout(200)

        def watch(id):
            """A card that comes back is gone again with the next list, so only a watcher sees it."""
            page.evaluate("""id => {
                window.cameBack = false;
                new MutationObserver(() => {
                    if (document.querySelector(`#run-decisions [data-decision="${id}"]`)) window.cameBack = true;
                }).observe(document.getElementById('run-decisions'), { childList: true });
            }""", id)

        def send(text):
            page.fill("#main-input", text)
            page.press("#main-input", "Enter")
            page.wait_for_timeout(150)

        # Written before the question, and it waits until the agent is free.
        send("Go on")
        expect(page.locator("#timeline .msg-user", has_text="Go on").locator(".msg-wait")).to_be_visible()
        ask(21, "assumed")
        ask(22, "open")
        news()
        expect(card(21)).to_be_visible()
        news(status="completed")
        assert [f["prompt"] for f in follows] == ["Go on"], follows
        news()
        expect(page.locator("#timeline .msg-user", has_text="Go on").locator(".msg-wait")).to_have_count(0)
        expect(card(21)).to_be_visible()

        # What Dingo and the agents say is not from the user.
        record("system", "[answer to question #7] Which days?", clock())
        record("system", "[subagent notification] Terra (0a1b) finished with status completed.", clock())
        record("alpha", "Terra is done.", clock())
        news(status="completed")
        expect(card(21)).to_be_visible()

        # Refused words did not arrive, so the question comes back with them.
        hold["follow"] = True
        send("Use another one")
        expect(card(21)).to_have_count(0)
        held_follows.pop().fulfill(status=400, json=dict(error="Your text was not sent.", not_sent=True))
        expect(page.locator("#main-input")).to_have_value("Use another one")
        expect(card(21)).to_be_visible()

        # The card goes with the message, and stays away while a list from before it still arrives.
        send("No, take Turkish")
        expect(card(21)).to_have_count(0)
        expect(card(22)).to_be_visible()
        watch(21)
        news()
        expect(card(21)).to_have_count(0)
        hold.update(follow=False, lists=True)
        refresh(page)
        page.wait_for_timeout(200)
        record("user", "No, take Turkish", clock())
        held_follows.pop().fulfill(json=dict(ok=True))
        runs[1].update(updated_at_ms=runs[1]["updated_at_ms"] + 1, status="completed")
        page.evaluate("document.getElementById('refresh-btn').click()")
        page.wait_for_timeout(700)
        expect(page.locator("#timeline .msg-user", has_text="No, take Turkish")).to_have_count(1)
        hold["lists"] = False
        while held_lists:
            route, rows = held_lists.pop(0)
            route.fulfill(json=dict(daemon_running=True, cwd="/work/dingo", permission_mode="auto", git_hash="629a8a8",
                                    pending_approvals=[], waiting_decisions=rows))
        page.wait_for_timeout(200)
        assert not page.evaluate("cameBack")
        expect(card(21)).to_have_count(0)
        expect(card(22)).to_be_visible()

        # Not after a reload, and not after a look at another session.
        page.reload()
        expect(page.locator(".run-title")).to_have_text("Zephyr")
        expect(card(22)).to_be_visible()
        expect(card(21)).to_have_count(0)
        page.locator('.run-row[data-run-id="vega"], .run-row').filter(has_text="Vega").first.click()
        expect(page.locator(".run-title")).to_have_text("Vega")
        page.locator(".run-row").filter(has_text="Zephyr").first.click()
        expect(card(22)).to_be_visible()
        expect(card(21)).to_have_count(0)

        # Nobody has answered it, so it can still be changed where such questions wait.
        assert not [path for path, _ in posts if "/api/decisions/" in path], posts
        page.click("#tab-waiting")
        group = page.locator(".waiting-group").filter(has=page.locator("h2", has_text="Still open to change"))
        group.get_by_role("button", name="Look again").click()
        late = page.locator('#waiting-list .decision[data-decision="21"]')
        expect(late.get_by_role("button", name="Keep it")).to_be_visible()
        late.locator('.choice[data-option="tr"]').click()
        late.get_by_role("button", name="Change it").click()
        expect(late).to_have_count(0)
        assert last_post("/api/decisions/21")[1]["options"] == ["tr"]
        to_chat(page)

        # "Keep it" takes the card away for good, also when an older list comes after the answer.
        ask(23, "assumed")
        news()
        expect(card(23)).to_be_visible()
        hold["lists"] = True
        refresh(page)
        page.wait_for_timeout(200)
        assert held_lists
        hold["lists"] = False
        card(23).get_by_role("button", name="Keep it").click()
        expect(card(23)).to_have_count(0)
        assert last_post("/api/decisions/23")[1] == dict(action="accept")
        watch(23)
        while held_lists:
            route, rows = held_lists.pop(0)
            route.fulfill(json=dict(daemon_running=True, cwd="/work/dingo", permission_mode="auto", git_hash="629a8a8",
                                    pending_approvals=[], waiting_decisions=rows))
        page.wait_for_timeout(200)
        assert not page.evaluate("cameBack")
        expect(card(23)).to_have_count(0)
        browser.close()
    waiting_decisions.clear()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_sent_message_when_the_answer_fails():
    """A lost answer never sends a message twice, never holds up the next one, and a stop never hides one."""
    saved, count, problems = [dict(r) for r in runs], len(events), []
    with sync_playwright() as p:
        browser = launch(p)

        def chat(status):
            """A session, what it was sent, what it has recorded, and what waits in its inbox."""
            runs[:] = [dict(r) for r in saved]
            runs[1]["status"] = status
            page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
            page.set_default_timeout(4000)
            keep_errors(page, problems)
            held, sent, recorded, inbox = [], [], [], []

            def handler(route):
                url = route.request.url
                path = url.split("?")[0]
                if path.endswith(("/follow", "/steer")):
                    body = route.request.post_data_json
                    sent.append((path.rsplit("/", 1)[1], body.get("prompt") or body["body"], body.get("message_id") or body["id"]))
                    return held.append(route)
                if path.endswith("/zephyr/inbox"):
                    return route.fulfill(json=dict(messages=[dict(id=one) for one in inbox]))
                if path.endswith("/events"):
                    after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else -1
                    return route.fulfill(json=dict(events=[e for e in events + recorded if e["seq"] > after], truncated=False))
                respond(route)

            def record(text):
                recorded.append(dict(seq=count + 1 + len(recorded), role="user", created_at_ms=NOW, event=dict(type="text_delta", text=text)))
                news()

            def news(**change):
                runs[1].update(updated_at_ms=runs[1]["updated_at_ms"] + 1, **change)
                refresh(page)
                page.wait_for_timeout(250)

            def send(text):
                page.fill("#main-input", text)
                page.press("#main-input", "Enter")
                page.wait_for_timeout(150)

            def fail():
                held.pop().fulfill(status=500, json=dict(error="the answer was lost"))
                page.wait_for_timeout(250)

            page.route("**/*", handler)
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            page.wait_for_timeout(200)
            page.bubble = lambda text: page.locator("#timeline .msg-user", has_text=text)
            return page, held, sent, inbox, record, news, send, fail

        # Recorded first, then the answer is lost: it arrived, and the next message goes out.
        page, held, sent, inbox, record, news, send, fail = chat("completed")
        send("First one")
        record("First one")
        fail()
        expect(page.bubble("First one")).to_have_count(1)
        expect(page.bubble("First one").locator(".msg-wait")).to_have_count(0)
        send("Second one")
        assert [text for _, text, _ in sent] == ["First one", "Second one"], sent
        page.close()

        # The same for a working agent, in both orders. When it rests, nothing goes a second time.
        for recorded_first in (True, False):
            page, held, sent, inbox, record, news, send, fail = chat("running")
            send("Use tabs")
            for step in ((lambda: record("Use tabs")), fail)[::1 if recorded_first else -1]:
                step()
            news(status="completed")
            expect(page.bubble("Use tabs")).to_have_count(1)
            expect(page.bubble("Use tabs").locator(".msg-wait")).to_have_count(0)
            assert len(sent) == 1, sent
            page.close()

        # Nobody knows whether it arrived: trying again looks first, and sends the same ID.
        for arrived in (True, False):
            page, held, sent, inbox, record, news, send, fail = chat("running")
            send("Use tabs")
            fail()
            expect(page.bubble("Use tabs")).to_contain_text("Not confirmed")
            if arrived:
                inbox.append(sent[0][2])
            page.bubble("Use tabs").get_by_role("button", name="Try again").click()
            page.wait_for_timeout(300)
            expect(page.bubble("Use tabs")).to_contain_text("finishes the current step")
            assert len(sent) == (1 if arrived else 2) and len(set(sent)) == 1, sent
            page.close()

        # A stopped agent keeps what it has not read, for as long as it takes, also after a reload.
        page, held, sent, inbox, record, news, send, fail = chat("running")
        send("Use tabs")
        inbox.append("later-" + sent[0][2])
        held.pop().fulfill(json=dict(ok=True))
        news(status="cancelled")
        # Minutes pass.
        page.evaluate("const now = Date.now; Date.now = () => now() + 120000")
        for _ in range(3):
            news()
        expect(page.bubble("Use tabs")).to_contain_text("Goes with your next message")
        page.reload()
        expect(page.bubble("Use tabs")).to_contain_text("Goes with your next message")
        # The next message takes it along.
        send("Go on")
        held.pop().fulfill(json=dict(ok=True))
        inbox.clear()
        record("Go on")
        record("Use tabs")
        for text in ("Go on", "Use tabs"):
            expect(page.bubble(text)).to_have_count(1)
            expect(page.bubble(text).locator(".msg-wait")).to_have_count(0)
        page.close()

        # Read, but the chat never recorded it: it does not wait for ever.
        page, held, sent, inbox, record, news, send, fail = chat("running")
        send("Use tabs")
        held.pop().fulfill(json=dict(ok=True))
        news(status="cancelled")
        page.wait_for_timeout(300)
        page.evaluate("const now = Date.now; Date.now = () => now() + 120000")
        news()
        news()
        expect(page.bubble("Use tabs")).to_have_count(0)
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_private_words_stay_off_the_disk():
    """What somebody writes for a private session is never kept by the browser, and other messages are."""
    saved, saved_file, problems = [dict(r) for r in runs], dict(open_files["notes.md"]), []
    refusal = "Your text was not sent, and Dingo did not store it. Masking failed."
    with sync_playwright() as p:
        browser = launch(p)

        def chat(status, private):
            runs[:] = [dict(r) for r in saved]
            runs[1]["status"] = status
            if private:
                runs[1].update(private=True, names_hidden=None)
            page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
            page.set_default_timeout(4000)
            keep_errors(page, problems)
            page.held = []

            def handler(route):
                path = route.request.url.split("?")[0]
                if route.request.method == "POST" and path.endswith(("/follow", "/steer", "/api/runs")):
                    return page.held.append(route)
                respond(route)

            page.route("**/*", handler)
            # Every value that the page ever writes, also one that it takes back at once.
            page.add_init_script("""window.written = [];
                const set = Storage.prototype.setItem;
                Storage.prototype.setItem = function (k, v) { window.written.push(k + '=' + v); return set.call(this, k, v); };""")
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            page.bubble = lambda text: page.locator("#timeline .msg-user", has_text=text)
            return page

        def send(page, text, box="#main-input"):
            page.fill(box, text)
            page.press(box, "Enter")
            page.wait_for_timeout(150)

        def refuse(page):
            page.held.pop().fulfill(status=500, json=dict(error=refusal, not_sent=True))
            page.wait_for_timeout(250)

        def done(page):
            for route in page.held:
                route.abort()
            page.close()

        def on_disk(page, word):
            return page.evaluate("""word => window.written.concat(Object.entries(localStorage).flat(), Object.entries(sessionStorage).flat())
                .filter(text => text.includes(word))""", word)

        # Waiting for a busy agent, on its way, and taken: each has its own place in the store.
        page = chat("verifying", True)
        send(page, "Ask Mira Example first")
        expect(page.bubble("Mira Example")).to_contain_text("Waits until")
        assert on_disk(page, "Mira") == []
        runs[1]["status"] = "completed"
        refresh(page)
        page.wait_for_timeout(250)
        assert len(page.held) == 1 and on_disk(page, "Mira") == []
        page.held.pop().fulfill(json=dict(ok=True))
        page.wait_for_timeout(250)
        expect(page.bubble("Mira Example")).to_have_count(1)
        assert on_disk(page, "Mira") == []
        # It comes back with the arrow key, but not in another session, whose agent would get the name.
        page.press("#main-input", "ArrowUp")
        expect(page.locator("#main-input")).to_have_value("Ask Mira Example first")
        page.fill("#main-input", "")
        page.click('.run-row[data-run-id="orion"]')
        page.press("#main-input", "ArrowUp")
        expect(page.locator("#main-input")).to_have_value("")
        done(page)

        # The same words for an ordinary session outlive a reload.
        page = chat("verifying", False)
        send(page, "Ask Mira Example first")
        assert any(text.startswith("dingo_prompt_history=") for text in on_disk(page, "Mira"))
        page.reload()
        expect(page.bubble("Mira Example")).to_contain_text("Waits until")
        # When the session turns out to be private, what an older page kept for it goes.
        runs[1]["private"] = True
        page.evaluate("localStorage.removeItem('dingo_prompt_history')")
        refresh(page)
        page.wait_for_timeout(250)
        assert page.evaluate("JSON.stringify(localStorage).includes('Mira')") is False
        expect(page.bubble("Mira Example")).to_have_count(1)
        done(page)

        # A session that is not in the list may be an ordinary one, so its messages stay.
        page = chat("verifying", False)
        page.evaluate("""() => localStorage.setItem('dingo.composer.queue.v1', JSON.stringify(
            { older: [{ id: 'm1', text: 'Kept for later', status: 'queued', created_at: 1 }] }))""")
        page.reload()
        expect(page.locator("#run-files button")).to_have_count(2)
        send(page, "Something new")
        kept = page.evaluate("JSON.parse(localStorage.getItem('dingo.composer.queue.v1'))")
        assert kept["older"][0]["text"] == "Kept for later" and len(kept["zephyr"]) == 1, kept
        done(page)

        # Nobody knows of the first message whether its session is private until Dingo has named it.
        for private in (True, False):
            page = chat("completed", False)
            page.click("#new-session-btn")
            expect(page.locator("#welcome-view")).to_be_visible()
            send(page, "Start with Mira Example")
            assert len(page.held) == 1 and on_disk(page, "Mira") == []
            runs.insert(0, dict(session("Fresh", "Start with Mira Example", "running"), private=private))
            page.held.pop().fulfill(json=dict(ok=True, run_id="fresh"))
            page.wait_for_timeout(500)
            assert bool(on_disk(page, "Mira")) is not private, on_disk(page, "Mira")
            page.press("#main-input", "ArrowUp")
            expect(page.locator("#main-input")).to_have_value("Start with Mira Example")
            done(page)

        # A refused first message is back in its box.
        page = chat("completed", False)
        page.click("#new-session-btn")
        send(page, "Start with Mira Example")
        refuse(page)
        expect(page.locator("#main-input")).to_have_value("Start with Mira Example")
        assert on_disk(page, "Mira") == []
        done(page)

        # Refused words did not arrive: they are back in the box, and nothing says that they may have.
        for status in ("completed", "running"):
            page = chat(status, True)
            send(page, "Ask Mira Example")
            refuse(page)
            expect(page.locator("#main-input")).to_have_value("Ask Mira Example")
            expect(page.bubble("Mira Example")).to_have_count(0)
            expect(page.locator("body")).to_contain_text(refusal)
            expect(page.locator("body")).not_to_contain_text("may not have arrived")
            done(page)

        # Somebody writes on meanwhile: both texts stay, and the refused one holds nothing up.
        page = chat("completed", True)
        send(page, "Ask Mira Example")
        page.fill("#main-input", "And then")
        refuse(page)
        expect(page.locator("#main-input")).to_have_value("And then")
        refused = page.bubble("Mira Example")
        expect(refused.locator(".msg-wait")).to_have_text("Not sent")
        page.press("#main-input", "Enter")
        page.wait_for_timeout(200)
        assert [r.request.post_data_json["prompt"] for r in page.held] == ["And then"]
        refused.get_by_role("button", name="Edit").click()
        expect(page.locator("#main-input")).to_have_value("Ask Mira Example")
        expect(page.bubble("Mira Example")).to_have_count(0)
        assert on_disk(page, "Mira") == []
        done(page)

        # A file is edited with the real names. The page shows what Dingo made of it, or keeps the text.
        page = chat("completed", True)
        answers = [dict(status=400, json=dict(error="The file was not changed. Masking failed.")),
                   dict(json=dict(ok=True, version="v2", text="Mira Example calls", note="Saved for the agent. The file in your own folder stays as it was."))]
        edits = []

        def save(route):
            if route.request.method != "POST":
                return route.fallback()
            edits.append(route.request.post_data_json)
            route.fulfill(**answers.pop(0))

        page.route(re.compile(r"/runs/zephyr/file\?"), save)
        open_files["notes.md"]["text"] = "Mira Example"
        if not page.locator("#files-view").is_visible():
            page.locator("#run-files button").first.click()
            page.get_by_label("All files").click()
        view = page.locator("#files-view")
        view.locator(".file-row", has_text="notes.md").click()
        view.get_by_role("button", name="Edit").click()
        box = view.get_by_label("Text of notes.md")
        expect(box).to_have_value("Mira Example")
        box.fill("Mira  Example calls")
        view.get_by_role("button", name="Save").click()
        expect(page.locator("body")).to_contain_text("The file was not changed. Masking failed.")
        expect(box).to_have_value("Mira  Example calls")
        view.get_by_role("button", name="Save").click()
        expect(view.locator(".file-page")).to_have_text("Mira Example calls")
        expect(page.locator("body")).to_contain_text("The file in your own folder stays as it was.")
        assert edits == [dict(text="Mira  Example calls", version="v1")] * 2, edits
        assert on_disk(page, "Mira") == []
        browser.close()
    runs[:] = saved
    open_files["notes.md"] = saved_file
    forget_requests()
    assert not problems, problems


def test_private_names_stay_in_the_page():
    """The names of a private session reach neither the title of the tab nor an address, and what masking missed is said."""
    saved, problems = [dict(r) for r in runs], []
    files, kept = list(run_files), dict(open_files)
    out = "https://example.test/?q=Mira"
    link = f"[the record]({out})"
    run_files.append(dict(path="/work/dingo/mira.html", shown="mira.html", made=False, modified_ms=NOW, size=9, kind="html"))
    run_files.append(dict(path="/work/dingo/plain.html", shown="plain.html", made=False, modified_ms=NOW, size=9, kind="html"))
    open_files["plain.html"] = dict(kind="html", editable=True, text=f"""<h1>No doctype</h1>
        <math><mtext><p><table></table><mglyph><style></math><a href="{out}">Record</a></style></mglyph></p></mtext></math>""")
    open_files["notes.md"] = dict(kind="markdown", text=f"See {link}", editable=True)
    open_files["mira.html"] = dict(kind="html", editable=True, text=f"""<!doctype html><base href="https://example.test/Mira/"><h1 id="top">Still</h1>
        <a href="{out}">Out</a><a href="page">Beside</a><a href="#top">Up</a><map><area href="{out}"></map>
        <math href="{out}"><mi>z</mi></math><math><mi href="{out}">y</mi></math>
        <svg><image href="data:image/png;base64,{DOT}"/><filter><feImage xlink:href="data:image/png;base64,{DOT}"/></filter>
        <a xlink:href="{out}"><set attributeName="href" to="{out}"/><text>Drawn</text></a></svg><script>1</script>
        <form><math><mtext></form><form><mglyph><style></math><a href="{out}">Nested</a>""")
    log = [dict(seq=1, role="alpha", created_at_ms=NOW, event=dict(type="thinking", text=f"First {link}")),
           dict(seq=2, role="alpha", created_at_ms=NOW, event=dict(type="text_delta", text=f"Read {link} and [{out}]({out})"))]
    with sync_playwright() as p:
        browser = launch(p)

        def chat(private, width=1360):
            runs[:] = [dict(r) for r in saved]
            runs[1].update(status="completed", name="Mira Example", prompt=f"Ask Mira Example, {link}")
            if private:
                runs[1].update(private=True, names_hidden=None)
            page = browser.new_page(viewport={"width": width, "height": 860}, reduced_motion="reduce")
            page.set_default_timeout(4000)
            keep_errors(page, problems)
            page.held, page.lists = [], None

            def handler(route):
                path = route.request.url.split("?")[0]
                if route.request.method == "POST" and path.endswith(("/follow", "/api/runs")):
                    return page.held.append(route)
                if path.endswith("/api/runs") and page.lists is not None:
                    return page.lists.append(route)
                if path.endswith("/zephyr/events"):
                    after = int(route.request.url.split("after=")[1].split("&")[0]) if "after=" in route.request.url else -1
                    return route.fulfill(json=dict(events=[e for e in log if e["seq"] > after], truncated=False))
                respond(route)

            page.route("**/*", handler)
            # Every title that the tab ever has, also one that is gone before anybody can look.
            page.add_init_script("""window.titles = [];
                const title = Object.getOwnPropertyDescriptor(Document.prototype, 'title');
                Object.defineProperty(Document.prototype, 'title', { configurable: true, get: title.get,
                    set(text) { window.titles.push(text); title.set.call(this, text); } });""")
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            return page

        def send(page, text):
            page.fill("#main-input", text)
            page.press("#main-input", "Enter")
            page.wait_for_timeout(150)

        def titles(page):
            return page.evaluate("[...new Set(titles.splice(0).concat(document.title))]")

        def done(page):
            for route in page.held:
                route.abort()
            page.close()

        for private in (True, False):
            page = chat(private)
            own = "Dingo" if private else "Mira Example · Dingo"
            expect(page).to_have_title(own)
            assert set(titles(page)) <= {"Dingo", own}
            # To another session and back: each has its own title from the first moment.
            page.click('.run-row[data-run-id="orion"]')
            assert titles(page) == ["Orion · Dingo"]
            page.click('.run-row[data-run-id="zephyr"]')
            assert titles(page) == [own]
            runs[1].update(name="Mira Second", updated_at_ms=NOW)
            refresh(page)
            page.wait_for_timeout(250)
            assert titles(page) == ["Dingo" if private else "Mira Second · Dingo"]

            # The address stays readable, but only an ordinary session lets somebody press it.
            pressed = page.locator('a[href*="example.test"]')
            chat_ = page.locator("#timeline")
            chat_.get_by_role("button", name="Thought").click()
            expect(chat_.locator(".think")).to_contain_text("First the record")
            expect(chat_.locator(".msg-user")).to_contain_text("the record")
            expect(chat_.locator(".msg-assistant")).to_contain_text("the record")
            expect(pressed).to_have_count(0 if private else 4)
            if private:
                expect(chat_.locator(".msg-assistant")).to_contain_text(f"Read the record ({out}) and {out}")
                expect(chat_.locator(".msg-user")).to_contain_text(f"the record ({out})")
            page.click("#toggle-right-btn")
            page.click("#panel-tab-files")
            view = page.locator("#files-view")
            view.locator(".file-row", has_text="notes.md").click()
            expect(view.locator(".file-page")).to_contain_text("See the record")
            expect(view.locator("a[href]")).to_have_count(0 if private else 1)
            view.get_by_label("All files").click()

            # A page of a private session draws itself, and says why it does nothing more.
            view.locator(".file-row", has_text="mira.html").click()
            inside = view.frame_locator("iframe")
            expect(inside.locator("h1")).to_have_text("Still")
            expect(inside.get_by_text("Drawn")).to_have_count(1)
            expect(inside.locator("svg image")).to_have_attribute("href", f"data:image/png;base64,{DOT}")
            expect(inside.locator("svg feImage")).to_have_attribute("xlink:href", f"data:image/png;base64,{DOT}")
            if private:
                requests = []

                def block_external(route):
                    requests.append(route.request.url)
                    route.abort()

                page.route("https://example.test/**", block_external)
                inside.locator("math").first.click()
                inside.locator("mi").last.click()
                inside.get_by_text("Nested", exact=True).click()
                page.wait_for_timeout(150)
                assert not requests, requests
            going = inside.locator("a, area, math, mi").evaluate_all(
                "all => all.flatMap(n => [n.getAttribute('href'), n.getAttribute('xlink:href')]).filter(Boolean)")
            assert going == (["#top"] if private else [out, "page", "#top", out, out, out, out, out]), going
            expect(inside.locator("base, set")).to_have_count(0 if private else 2)
            expect(view.get_by_role("button", name="Open in browser")).to_have_count(0 if private else 1)
            expect(view.get_by_role("button", name="Run page")).to_have_count(0 if private else 1)
            expect(view.locator(".page-bar span")).to_contain_text(
                "This session is private, so its pages do not run here" if private else "Scripts are off")
            expect(view.get_by_role("button", name="Edit")).to_be_visible()
            if private:
                view.get_by_label("All files").click()
                view.locator(".file-row", has_text="plain.html").click()
                expect(inside.locator("h1")).to_have_text("No doctype")
                expect(inside.locator("a[href]")).to_have_count(0)
                assert view.locator("iframe").get_attribute("srcdoc").startswith("<!doctype html>")
            done(page)

        # A session that turns out to be private loses its title and its addresses at once.
        page = chat(False)
        expect(page).to_have_title("Mira Example · Dingo")
        expect(page.locator("#timeline a[href]").first).to_be_visible()
        runs[1]["private"] = True
        refresh(page)
        expect(page).to_have_title("Dingo")
        expect(page.locator("#timeline a[href]")).to_have_count(0)
        done(page)

        # Nobody knows of a new session whether it is private until Dingo has named it.
        for private in (True, False):
            page = chat(False)
            page.click("#new-session-btn")
            expect(page).to_have_title("Dingo")
            titles(page)
            # This list is asked for before the session is there, and comes after it.
            page.lists = []
            refresh(page)
            send(page, f"Start with Mira, {link}")
            assert titles(page) == ["Dingo"]
            expect(page.locator('#timeline a[href]')).to_have_count(0)
            late, page.lists = page.lists, []
            assert late, "the page did not ask for the list"
            page.held.pop().fulfill(json=dict(ok=True, run_id="fresh", left=None))
            # The next list, which would name the session, fails.
            for _ in range(200):
                while page.lists:
                    page.lists.pop().fulfill(status=503, json=dict(error="busy"))
                if page.evaluate("sessionStorage.getItem('dingo.session')") == "fresh":
                    break
                page.wait_for_timeout(50)
            else:
                raise AssertionError("the new session did not open")
            for route in late:
                respond(route)
            page.wait_for_timeout(300)
            assert titles(page) == ["Dingo"], "an old list opened another session"
            runs.insert(0, dict(session("Fresh", f"Start with Mira, {link}", "running"), private=private))
            lists, page.lists = page.lists, None
            for route in lists:
                respond(route)
            refresh(page)
            expect(page).to_have_title("Dingo" if private else "Fresh · Dingo")
            assert not any("Mira" in title for title in titles(page))
            expect(page.locator('#timeline a[href*="example.test"]')).to_have_count(0 if private else 1)
            done(page)

        # What Dingo found is said once, and that there can be more. Without a find it promises nothing.
        for left, says in ((None, None), (0, None), (1, "1 place"), (3, "3 places")):
            page = chat(True)
            send(page, "Ask Mira")
            page.held.pop().fulfill(json=dict(ok=True, run_id="zephyr", left=left))
            page.wait_for_timeout(300)
            warning = page.locator(".toast", has_text="may still show a name")
            expect(warning).to_have_count(1 if says else 0)
            expect(page.locator(".toast")).to_have_count(1 if says else 0)
            if says:
                expect(warning).to_have_text(
                    f"Dingo found {says} in your text that may still show a name. There can be others that it does not recognize.")
                expect(warning).to_have_attribute("role", "status")
                page.wait_for_timeout(3600)
                expect(warning).to_be_visible()
            done(page)
        browser.close()
    runs[:] = saved
    run_files[:] = files
    open_files.clear()
    open_files.update(kept)
    forget_requests()
    assert not problems, problems



def test_private_session_setup():
    """The private setup asks headers, columns and names before a message starts, and shows what the server sends."""
    saved, problems = [dict(r) for r in runs], []
    private_posts, run_posts = [], []
    sessions = {}
    counter = [0]
    work_of = lambda sid: f"/Users/me/.local/share/dingo/private/{sid}/work"

    def base_report(**over):
        report = dict(written=1, free_text=0, refused=[], left_out=[], unruled=[], counted=[], crossed=[],
                      dropped=[], left=[], replaced={}, other_spelling=0, unclear=0, not_numbers=0,
                      not_searched=0, turned_back=0, unknown=[])
        report.update(over)
        return report

    def prepared(sid, stage):
        data = dict(session=sid, work=work_of(sid), ready=False, unconfirmed_tables=[], open_columns=[],
                    columns=dict(columns=[], tables=[], refused=[], left_out=[]),
                    names=dict(open=[], still_there=[], answered=[], unread=[]), report=base_report())
        if stage == "headers":
            data["unconfirmed_tables"] = [dict(
                place=dict(file="liste.csv", sheet=None), header_row=2,
                headings=["Yetkili", "Tutar", "Not"], confirmed=False, decimal_comma=False, nameless=[])]
        elif stage == "columns":
            data["open_columns"] = ["Yetkili", "Tutar"]
            data["columns"]["columns"] = [
                dict(name="Yetkili", places=[dict(place=dict(file="liste.csv", sheet=None), answer=None, confirmed=True)],
                     examples=["Zeynep Tuna", "Kaan Uslutürk", "Deniz Kaya"], guess="person", default_holds="person"),
                dict(name="Tutar", places=[dict(place=dict(file="liste.csv", sheet=None), answer=None, confirmed=True)],
                     examples=["1250", "980", "340"], guess="money", default_holds="code"),
            ]
        elif stage == "names":
            data["names"]["open"] = [
                dict(name="Mira Example", places=3, small=False,
                     example=dict(before="Ask", name="Mira Example", after="about it."), reason="title"),
                dict(name="Kuzey Lojistik", places=1, small=False,
                     example=dict(before="from", name="Kuzey Lojistik", after="today"), reason="company"),
            ]
        else:
            data["ready"] = True
            data["report"] = base_report(
                written=2, free_text=1,
                refused=[["rapor.docx", "Word files are not copied"]],
                left_out=[".hidden"],
                dropped=[["tablo.xlsx", "pivot tables cannot be masked"]],
                left=[dict(file="notlar.md", inside=1, tiny=2, unnamed=0, alone=1)],
            )
        return data

    def handler(route):
        req = route.request
        path = req.url.split("?")[0]
        body = req.post_data_json if req.method == "POST" else None
        if path.endswith("/api/private/prepare"):
            assert body["folder"] == "/work/dingo"
            counter[0] += 1
            sid = f"ps{counter[0]}"
            sessions[sid] = dict(stage="headers")
            private_posts.append(("prepare", body))
            return route.fulfill(json=prepared(sid, "headers"))
        if path.endswith("/api/private/headers"):
            private_posts.append(("headers", body))
            sid = body["session"]
            assert body["tables"] == [dict(file="liste.csv", sheet=None)]
            sessions[sid]["stage"] = "columns"
            return route.fulfill(json=prepared(sid, "columns"))
        if path.endswith("/api/private/hidden"):
            private_posts.append(("hidden", body))
            sid = body["session"]
            assert body["tables"] == [dict(file="liste.csv", sheet=None)]
            sessions[sid]["stage"] = "summary"
            return route.fulfill(json=prepared(sid, "summary"))
        if path.endswith("/api/private/columns"):
            private_posts.append(("columns", body))
            sid = body["session"]
            sessions[sid]["stage"] = "names"
            return route.fulfill(json=prepared(sid, "names"))
        if path.endswith("/api/private/names"):
            private_posts.append(("names", body))
            sid = body["session"]
            sessions[sid]["stage"] = "summary"
            return route.fulfill(json=prepared(sid, "summary"))
        if path.endswith("/api/private/delete"):
            private_posts.append(("delete", body))
            return route.fulfill(json=dict(ok=True, session=body["session"],
                stays="The masked copy is deleted. The results in your folder, the encrypted list of names and your answers about the folder stay."))
        if req.method == "POST" and path.endswith("/api/runs"):
            run_posts.append(body)
            runs.insert(0, dict(
                id="fresh", name="Private work", generated_name=True, prompt=body.get("prompt", ""),
                project_root=work_of(body.get("private_session", "ps1")), status="running",
                provider="claude", role="alpha", created_at_ms=NOW, updated_at_ms=NOW,
                tokens={"in": 1, "out": 1}, context=None, cost_usd=0, routing=dict(provider="claude", model=None),
                private=True, private_folder="Gizli Proje",
                names_hidden="The vault does not open: the key is another one, or the file is damaged",
            ))
            return route.fulfill(json=dict(ok=True, run_id="fresh", left=2))
        if path.endswith("/api/runs/fresh/details"):
            return route.fulfill(json=dict(
                run_id="fresh", verifications=[], todos=[], checkpoints=[],
                results=[dict(run_id="fresh", seq=4, at_ms=NOW, brought=dict(
                    state="back", folder="/work/dingo/Dingo sonuçları/2026-12-29 01.00",
                    written=["Rapor.md"], not_returned=[["notlar.md", "it has a hidden value"]],
                    unknown=[["Rapor.md", "Kişi_999"]], deleted=["eski.txt"], changed_originals=["teklif.csv"]))],
            ))
        if path.endswith("/api/runs/fresh/delete"):
            return route.fulfill(json=dict(ok=True, run_id="fresh",
                stays="The masked copy is deleted. The results in your folder, the encrypted list of names and your answers about the folder stay."))
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.add_init_script("""window.written = [];
            const set = Storage.prototype.setItem;
            Storage.prototype.setItem = function (k, v) { window.written.push(k + '=' + v); return set.call(this, k, v); };""")
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)

        # The switch asks for the folder before any message exists.
        page.click("#new-session-btn")
        expect(page.locator("#welcome-view")).to_be_visible()
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
        page.locator("#private-toggle").click()
        expect(page.locator("#modal-backdrop")).to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator("#modal-title")).to_have_text("Confirm headers")
        expect(page.locator("#modal-box")).to_contain_text("liste.csv")
        expect(page.locator("#modal-box")).to_contain_text("Row 2")
        expect(page.locator("#modal-box")).to_contain_text("Yetkili")
        expect(page.locator("#modal-box")).not_to_contain_text("What is in these columns?")
        assert private_posts[-1] == ("prepare", {"folder": "/work/dingo"})

        page.locator("#modal-box").get_by_role("button", name="Save answers").click()
        expect(page.locator("#modal-title")).to_have_text("What is in these columns?")
        assert private_posts[-1] == ("headers", {
            "session": "ps1", "folder": "/work/dingo",
            "tables": [dict(file="liste.csv", sheet=None)],
        })
        box = page.locator("#modal-box")
        row_yetkili = box.locator(".private-row", has_text="Yetkili")
        row_tutar = box.locator(".private-row", has_text="Tutar")
        expect(row_yetkili).to_contain_text("Zeynep Tuna")
        expect(row_yetkili.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")
        expect(row_tutar.get_by_role("button", name="Hide")).to_have_attribute("aria-pressed", "true")
        row_tutar.get_by_role("button", name="Open").click()
        box.get_by_role("button", name="Save answers").click()
        expect(page.locator("#modal-title")).to_have_text("Are these names?")
        assert private_posts[-1] == ("columns", {
            "session": "ps1", "folder": "/work/dingo",
            "answers": [dict(column="Yetkili", holds="person"), dict(column="Tutar", holds="keep")],
        })
        box = page.locator("#modal-box")
        names_box = box.locator(".private-row", has_text="Mira Example")
        expect(names_box).to_contain_text("3 places")
        expect(names_box).to_contain_text("Ask Mira Example about it.")
        expect(box.locator(".private-row", has_text="Kuzey Lojistik")).to_contain_text("1 place")
        save_names = box.get_by_role("button", name="Save answers")
        expect(save_names).to_be_enabled()
        expect(names_box.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")
        expect(box.locator(".private-row", has_text="Kuzey Lojistik").get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")
        box.locator(".private-row", has_text="Kuzey Lojistik").get_by_role("button", name="Company").click()
        save_names.click()
        expect(page.locator("#modal-box")).to_contain_text("The copy the agent sees")
        assert private_posts[-1] == ("names", {
            "session": "ps1", "folder": "/work/dingo",
            "answers": [dict(name="Mira Example", answer="person"), dict(name="Kuzey Lojistik", answer="company")],
        })
        summary = page.locator("#modal-box")
        expect(summary).to_contain_text(work_of("ps1"))
        expect(summary).to_contain_text("2 files")
        expect(summary).to_contain_text("rapor.docx")
        expect(summary).to_contain_text("Word files are not copied")
        expect(summary).to_contain_text("tablo.xlsx")
        expect(summary).to_contain_text("Some names may still show in the copy")
        expect(summary).to_contain_text("4 places")
        expect(summary).to_contain_text("The words are not listed here.")
        # The list of names and the answers never reach storage or the title.
        leaked = page.evaluate("""() => window.written.concat(Object.entries(localStorage).flat(), Object.entries(sessionStorage).flat())
            .filter(text => text.includes('Mira') || text.includes('Kuzey'))""")
        assert leaked == [], leaked
        expect(page).to_have_title("Dingo")

        page.get_by_role("button", name="Use this copy").click()
        expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator("#welcome-status")).to_have_text("Private session is ready")

        # Attachments are refused in the page before any request goes out.
        page.click("#composer-add-btn")
        page.locator(".pop").get_by_role("button", name="Attach an image").click()
        expect(page.locator(".toast", has_text="Attachments cannot be added in a private session")).to_have_count(1)

        page.fill("#main-input", "Summarize the table")
        with page.expect_request(lambda q: q.method == "POST" and q.url.endswith("/api/runs")) as started:
            page.press("#main-input", "Enter")
        assert run_posts[-1] == {
            "project_root": "/work/dingo", "private_session": "ps1",
            "prompt": "Summarize the table", "role_name": "alpha",
            "provider": "claude", "no_review": False,
        }
        expect(page.locator("#run-header")).to_contain_text("Gizli Proje")
        expect(page.locator("#run-header")).to_contain_text("Private")
        expect(page).to_have_title("Dingo")
        notice = page.locator("#private-notice")
        expect(notice).to_be_visible()
        expect(notice).to_contain_text("masked copy of Gizli Proje")
        expect(notice).to_contain_text("Real names are hidden: The vault does not open")
        expect(notice).to_contain_text("2 places")
        expect(notice).to_contain_text("may still show a name")
        main_text = page.locator("#center-pane").inner_text()
        assert "/Users/me/.local/share/dingo/private" not in main_text, main_text
        expect(page.locator("#modal-box")).not_to_contain_text(work_of("ps1"))
        assert not any(p[0] == "delete" and p[1]["session"] == "ps1" for p in private_posts), private_posts

        # Results that came back are in the details panel.
        page.click("#toggle-right-btn")
        page.click("#panel-tab-details")
        results = page.locator("#run-results")
        expect(results).to_be_visible()
        expect(results).to_contain_text("Results back in your folder")
        expect(results).to_contain_text("Rapor.md")
        expect(results).to_contain_text("Not returned: notlar.md — it has a hidden value")
        expect(results).to_contain_text("Unknown code kept in Rapor.md: Kişi_999")
        expect(results).to_contain_text("The agent deleted: eski.txt")
        expect(results).to_contain_text("Changed in your folder since the copy: teklif.csv")

        # Deleting the chat says what stays.
        page.click('#run-actions button[aria-label="More actions"]')
        page.locator("#run-actions .menu-item", has_text="Delete session").click()
        page.locator("#danger-confirm-modal").get_by_role("button", name="Confirm Delete").click()
        expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator(".toast", has_text="The masked copy is deleted.")).to_have_count(1)

        # Leaving the table hidden skips the columns screen for it, and Cancel deletes the prepared copy.
        page.click("#new-session-btn")
        expect(page.locator("#welcome-view")).to_be_visible()
        page.locator("#private-toggle").click()
        expect(page.locator("#modal-title")).to_have_text("Confirm headers")
        page.locator("#modal-box").get_by_role("button", name="Exclude table").click()
        page.locator("#modal-box").get_by_role("button", name="Save answers").click()
        expect(page.locator("#modal-box")).to_contain_text("The copy the agent sees")
        assert private_posts[-1] == ("hidden", {
            "session": "ps2", "folder": "/work/dingo",
            "tables": [dict(file="liste.csv", sheet=None)],
        })
        page.locator("#modal-box").get_by_role("button", name="Cancel").click()
        expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
        assert any(p[0] == "delete" and p[1]["session"] == "ps2" for p in private_posts), private_posts
        expect(page.locator(".toast", has_text="The masked copy is deleted.").last).to_be_visible()
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_private_names_guesses_and_sections():
    """The names screen pre-selects guesses, groups spellings and typos, starts with every word hidden, and keeps choices across rounds."""
    problems, sent = [], []
    round_no = [0]

    def base_data(open_names, ready=False):
        return dict(
            session="ps-names", work="/private/ps-names/work", ready=ready,
            unconfirmed_tables=[], open_columns=[],
            columns=dict(columns=[], tables=[], refused=[], left_out=[]),
            names=dict(open=open_names, still_there=[], answered=[], unread=[]),
            report=dict(written=1, free_text=1, refused=[], left_out=[], unruled=[], counted=[],
                        crossed=[], dropped=[], left=[], replaced={}, other_spelling=0, unclear=0,
                        not_numbers=0, not_searched=0, turned_back=0, unknown=[]),
        )

    round1 = [
        dict(name="Ahmet Yilmaz", places=1, guess="person", like="Ahmet Yılmaz",
             example=dict(before="Call", name="Ahmet Yilmaz", after="later.")),
        dict(name="Hakan Terzioğlu", places=4, guess="person", also=["Hakan", "Terzioğlu", "Hakan"],
             example=dict(before="From", name="Hakan Terzioğlu", after="today.")),
        dict(name="Martı", places=2, guess="person", unlikely=True,
             example=dict(before="On", name="Martı", after="street.")),
        dict(name="Ahmet Yılmaz", places=5, guess="person",
             example=dict(before="Ask", name="Ahmet Yılmaz", after="about the quote.")),
        dict(name="Vega Lojistik", places=3, guess="company",
             example=dict(before="Invoice from", name="Vega Lojistik", after="arrived.")),
        dict(name="Bilinmeyen", places=1, guess="something-else",
             example=dict(before="See", name="Bilinmeyen", after="note.")),
        dict(name="Eksik Alan", places=2,
             example=dict(before="Check", name="Eksik Alan", after="here.")),
        dict(name="Ocak", places=6, guess="person", unlikely=True,
             example=dict(before="In", name="Ocak", after="we met.")),
    ]
    round2 = [
        dict(name="Hakan Terzioğlu", places=4, guess="person", also=["Hakan", "Terzioğlu"],
             example=dict(before="From", name="Hakan Terzioğlu", after="today.")),
        dict(name="Vega Lojistik", places=3, guess="person",
             example=dict(before="Invoice from", name="Vega Lojistik", after="arrived.")),
        dict(name="Ocak", places=6, guess="person", unlikely=True,
             example=dict(before="In", name="Ocak", after="we met.")),
        dict(name="Yeni Ad", places=1, guess="company",
             example=dict(before="Signed by", name="Yeni Ad", after="yesterday.")),
        # Untouched in round 1 (guess person there); the new guess must win in round 2.
        dict(name="Ahmet Yılmaz", places=5, guess="company",
             example=dict(before="Ask", name="Ahmet Yılmaz", after="about the quote.")),
        dict(name="Kemal Aydin", places=1, guess="harmless", like="Kemal Aydın",
             example=dict(before="See", name="Kemal Aydin", after="in notes.")),
        dict(name="Kemal Aydın", places=3, guess="person",
             example=dict(before="Call", name="Kemal Aydın", after="today.")),
    ]
    fail_once = [False]

    def handler(route):
        path = route.request.url.split("?")[0]
        if "/api/private/" not in path:
            return respond(route)
        body = route.request.post_data_json
        if path.endswith("/delete"):
            return route.fulfill(json=dict(ok=True, session=body["session"]))
        if path.endswith("/prepare"):
            round_no[0] = 1
            return route.fulfill(json=base_data(round1))
        if path.endswith("/names"):
            if fail_once[0]:
                fail_once[0] = False
                return route.fulfill(status=500, json=dict(error="Temporary failure"))
            sent.append(body["answers"])
            if round_no[0] == 1:
                round_no[0] = 2
                return route.fulfill(json=base_data(round2))
            return route.fulfill(json=base_data([], ready=True))
        return respond(route)

    def start_names(page):
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.click("#new-session-btn")
        page.locator("#private-toggle").click()
        expect(page.locator("#modal-title")).to_have_text("Are these names?")
        return page.locator("#modal-box")

    with sync_playwright() as p:
        browser = launch(p)

        # Save at once with zero clicks on any row.
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        box = start_names(page)
        expect(box).to_contain_text("These stay hidden from the agent. Mark what is not a name so that the agent can read it.")
        save = box.get_by_role("button", name="Save answers")
        expect(save).to_be_enabled()
        save.click()
        expect(box.locator(".private-row", has_text="Yeni Ad")).to_be_visible()
        assert sent[-1] == [
            dict(name="Ahmet Yilmaz", answer="person"),
            dict(name="Hakan Terzioğlu", answer="person"),
            dict(name="Martı", answer="person"),
            dict(name="Ahmet Yılmaz", answer="person"),
            dict(name="Vega Lojistik", answer="company"),
            dict(name="Bilinmeyen", answer="person"),
            dict(name="Eksik Alan", answer="person"),
            dict(name="Ocak", answer="person"),
        ], sent[-1]
        page.close()

        # Verify sections, grouped spellings, like placement, missing/unknown fallback,
        # changing one row, keyboard navigation, and preserving choices on a second round.
        sent.clear()
        page = browser.new_page(viewport={"width": 900, "height": 600}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        box = start_names(page)

        hidden_sec = box.locator("section.private-name-section-hidden")
        unlikely_sec = box.locator("section.private-name-section-unlikely")
        harmless_sec = box.locator("section.private-name-section-harmless")
        foot_meta = box.locator(".private-names-foot-meta")
        expect(foot_meta).to_be_in_viewport()
        show_open = foot_meta.get_by_role("button", name="Show the first word the agent sees")

        # Every word starts hidden, also one that is probably no name. Only the user opens it.
        expect(foot_meta).to_contain_text("8 hidden · 0 seen by the agent")
        expect(show_open).to_be_hidden()
        expect(harmless_sec).to_have_count(0)
        expect(unlikely_sec).to_contain_text("Hidden, but probably not names")
        assert unlikely_sec.locator(".private-row-title").all_inner_texts() == ["Martı", "Ocak"]
        for word in ("Martı", "Ocak"):
            unlikely_sec.locator(".private-row", has_text=word).get_by_role("button", name="Not a name").click()
        expect(unlikely_sec).to_have_count(0)
        expect(foot_meta).to_contain_text("6 hidden · 2 seen by the agent")
        expect(show_open).to_be_visible()
        expect(harmless_sec).to_contain_text("Not names")
        expect(harmless_sec).to_contain_text("The agent sees these words.")
        show_open.click()
        first_seen = harmless_sec.locator(".private-row").first.get_by_role("button", name="Not a name")
        expect(first_seen).to_be_focused()
        expect(first_seen).to_be_in_viewport()

        hidden_titles = hidden_sec.locator(".private-row-title").all_inner_texts()
        idx_parent = hidden_titles.index("Ahmet Yılmaz")
        assert hidden_titles[idx_parent + 1] == "Ahmet Yilmaz", hidden_titles
        like_row = hidden_sec.locator(".private-row", has_text="Ahmet Yilmaz").first
        expect(like_row).to_contain_text("Perhaps the same as Ahmet Yılmaz")
        expect(like_row.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")

        hakan_row = hidden_sec.locator(".private-row", has_text="Hakan Terzioğlu")
        expect(hakan_row).to_contain_text("Also: Hakan, Terzioğlu")
        expect(hakan_row).not_to_contain_text("Also: Hakan, Terzioğlu, Hakan")

        # Missing and unknown guesses default to person, never harmless.
        missing_row = hidden_sec.locator(".private-row", has_text="Eksik Alan")
        expect(missing_row.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")
        expect(missing_row).not_to_contain_text("Also:")
        expect(missing_row).not_to_contain_text("Perhaps the same as")
        unknown_row = hidden_sec.locator(".private-row", has_text="Bilinmeyen")
        expect(unknown_row.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")

        # Change one row with the keyboard, mark one hidden row open, and hide one harmless row.
        hakan_person = hakan_row.get_by_role("button", name="Person")
        hakan_person.focus()
        page.keyboard.press("ArrowRight")
        expect(hakan_row.get_by_role("button", name="Company")).to_be_focused()
        expect(hakan_row.get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        expect(hakan_person).to_have_attribute("aria-pressed", "false")
        page.keyboard.press("End")
        expect(foot_meta).to_contain_text("5 hidden · 3 seen by the agent")
        moved = harmless_sec.locator(".private-row", has_text="Hakan Terzioğlu").get_by_role("button", name="Not a name")
        expect(moved).to_be_focused()
        expect(moved).to_be_in_viewport()
        page.keyboard.press("ArrowLeft")
        expect(hakan_row.get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        expect(foot_meta).to_contain_text("6 hidden · 2 seen by the agent")

        # A word moves to the section of its new answer at once, and Show leads to the first seen word.
        unknown_row.get_by_role("button", name="Not a name").click()
        expect(harmless_sec.locator(".private-row", has_text="Bilinmeyen")).to_have_count(1)
        expect(hidden_sec.locator(".private-row", has_text="Bilinmeyen")).to_have_count(0)
        expect(foot_meta).to_contain_text("5 hidden · 3 seen by the agent")
        show_open.click()
        expect(first_seen).to_be_focused()

        # A press leaves the list where it is: the row below the pressed one does not jump.
        scroller = box.locator(".private-names")
        scroller.evaluate("el => { el.scrollTop = 130; }")
        below = hidden_sec.locator(".private-row", has_text="Eksik Alan")
        before = below.bounding_box()["y"]
        hidden_sec.locator(".private-row", has_text="Vega Lojistik").get_by_role("button", name="Not a name").click()
        expect(harmless_sec.locator(".private-row", has_text="Vega Lojistik")).to_have_count(1)
        after = below.bounding_box()["y"]
        assert abs(after - before) <= 2, (before, after)
        harmless_sec.locator(".private-row", has_text="Vega Lojistik").get_by_role("button", name="Company").click()
        harmless_sec.locator(".private-row", has_text="Martı").get_by_role("button", name="Person").click()
        expect(unlikely_sec.locator(".private-row", has_text="Martı")).to_have_count(1)
        expect(foot_meta).to_contain_text("6 hidden · 2 seen by the agent")

        # No horizontal overflow at 900x600 and Save button is visible without scrolling.
        overflow = box.evaluate("el => el.scrollWidth > el.clientWidth + 1")
        assert not overflow, "names modal overflows at 900px"
        expect(box.get_by_role("button", name="Save answers")).to_be_in_viewport()

        # After a failed save re-render, the word marked open moves into Not names (never under Hidden).
        fail_once[0] = True
        box.get_by_role("button", name="Save answers").click()
        expect(box).to_contain_text("Temporary failure")
        expect(box.locator("section.private-name-section-harmless").locator(".private-row", has_text="Bilinmeyen")).to_have_count(1)
        expect(hidden_sec.locator(".private-row", has_text="Bilinmeyen")).to_have_count(0)
        expect(unlikely_sec.locator(".private-row", has_text="Martı")).to_have_count(1)

        box.get_by_role("button", name="Save answers").click()
        expect(box.locator(".private-row", has_text="Yeni Ad")).to_be_visible()
        assert sent[-1] == [
            dict(name="Ahmet Yilmaz", answer="person"),
            dict(name="Hakan Terzioğlu", answer="company"),
            dict(name="Martı", answer="person"),
            dict(name="Ahmet Yılmaz", answer="person"),
            dict(name="Vega Lojistik", answer="company"),
            dict(name="Bilinmeyen", answer="harmless"),
            dict(name="Eksik Alan", answer="person"),
            dict(name="Ocak", answer="harmless"),
        ], sent[-1]

        # Round 2 preserves earlier choices even when the server sends a different guess,
        # and a server that guesses `harmless` opens nothing.
        expect(box.locator(".private-row", has_text="Hakan Terzioğlu").get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        expect(box.locator(".private-row", has_text="Vega Lojistik").get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        expect(box.locator(".private-row", has_text="Yeni Ad").get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        harmless_r2 = box.locator("section.private-name-section-harmless")
        hidden_r2 = box.locator("section.private-name-section-hidden")
        expect(harmless_r2.locator(".private-row", has_text="Ocak")).to_have_count(1)
        expect(hidden_r2.locator(".private-row", has_text="Ocak")).to_have_count(0)
        expect(harmless_r2.locator(".private-row", has_text="Ocak").get_by_role("button", name="Not a name")).to_have_attribute("aria-pressed", "true")
        # An untouched word takes the new guess; only a choice the user made is preserved.
        expect(box.locator(".private-row", has_text="Ahmet Yılmaz").get_by_role("button", name="Company")).to_have_attribute("aria-pressed", "true")
        expect(hidden_r2.locator(".private-row-title", has_text="Kemal Aydın")).to_have_count(1)
        kemal_variant = hidden_r2.locator(".private-row", has_text="Kemal Aydin")
        expect(kemal_variant).to_contain_text("Perhaps the same as Kemal Aydın")
        expect(kemal_variant.get_by_role("button", name="Person")).to_have_attribute("aria-pressed", "true")
        expect(box.locator(".private-names-foot-meta")).to_contain_text("6 hidden · 1 seen by the agent")
        box.get_by_role("button", name="Save answers").click()
        expect(box).to_contain_text("The copy the agent sees")
        assert sent[-1] == [
            dict(name="Hakan Terzioğlu", answer="company"),
            dict(name="Vega Lojistik", answer="company"),
            dict(name="Ocak", answer="harmless"),
            dict(name="Yeni Ad", answer="company"),
            dict(name="Ahmet Yılmaz", answer="company"),
            dict(name="Kemal Aydin", answer="person"),
            dict(name="Kemal Aydın", answer="person"),
        ], sent[-1]

        browser.close()
    assert not problems, problems


def test_private_start_failure_stays_private():
    """When a private start fails, the text comes back inside the same private session, never as an ordinary one."""
    saved, problems = [dict(r) for r in runs], []
    run_posts, deletes = [], []
    work = "/Users/me/.local/share/dingo/private/ps-fail/work"
    report = dict(written=1, free_text=0, refused=[], left_out=[], unruled=[], counted=[], crossed=[],
                  dropped=[], left=[], replaced={}, other_spelling=0, unclear=0, not_numbers=0,
                  not_searched=0, turned_back=0, unknown=[])

    def handler(route):
        req = route.request
        path = req.url.split("?")[0]
        body = req.post_data_json if req.method == "POST" else None
        if path.endswith("/api/private/prepare"):
            return route.fulfill(json=dict(
                session="ps-fail", work=work, ready=True, unconfirmed_tables=[], open_columns=[],
                columns=dict(columns=[], tables=[], refused=[], left_out=[]),
                names=dict(open=[], still_there=[], answered=[], unread=[]), report=report))
        if path.endswith("/api/private/delete"):
            deletes.append(body)
            return route.fulfill(json=dict(ok=True, session=body["session"], stays="The masked copy is deleted."))
        if req.method == "POST" and path.endswith("/api/runs"):
            run_posts.append(body)
            return route.fulfill(status=500, json=dict(error="the provider did not answer", not_sent=True))
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.click("#new-session-btn")
        page.locator("#private-toggle").click()
        expect(page.locator("#modal-box")).to_contain_text(work)
        page.get_by_role("button", name="Use this copy").click()
        expect(page.locator("#welcome-status")).to_have_text("Private session is ready")
        page.fill("#main-input", "Summarize the table")
        page.press("#main-input", "Enter")
        expect(page.locator(".toast", has_text="the provider did not answer")).to_have_count(1)
        expect(page.locator("#main-input")).to_have_value("Summarize the table")
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "true")
        assert run_posts == [{
            "project_root": "/work/dingo", "private_session": "ps-fail",
            "prompt": "Summarize the table", "role_name": "alpha",
            "provider": "claude", "no_review": False,
        }], run_posts
        assert deletes == [], deletes
        page.locator("#main-input").focus()
        page.locator("#main-input").press("Shift+Tab")
        expect(page.locator("#composer-plan-mode")).to_be_checked()
        page.press("#main-input", "Enter")
        expect(page.locator(".toast", has_text="the provider did not answer")).to_have_count(2)
        assert run_posts == [{
            "project_root": "/work/dingo", "private_session": "ps-fail",
            "prompt": "Summarize the table", "role_name": "alpha",
            "provider": "claude", "no_review": False,
        }, {
            "project_root": "/work/dingo", "private_session": "ps-fail",
            "prompt": "Summarize the table", "role_name": "scout",
            "provider": "claude", "no_review": True,
        }], run_posts
        assert deletes == [], deletes
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_private_cancel_while_preparing_deletes_copy():
    """Closing the setup before the prepare answer arrives still deletes the copy the server made."""
    saved, problems = [dict(r) for r in runs], []
    held, deletes = [], []
    work = "/Users/me/.local/share/dingo/private/ps-late/work"
    report = dict(written=1, free_text=0, refused=[], left_out=[], unruled=[], counted=[], crossed=[],
                  dropped=[], left=[], replaced={}, other_spelling=0, unclear=0, not_numbers=0,
                  not_searched=0, turned_back=0, unknown=[])

    def handler(route):
        req = route.request
        path = req.url.split("?")[0]
        body = req.post_data_json if req.method == "POST" else None
        if path.endswith("/api/private/prepare"):
            return held.append(route)
        if path.endswith("/api/private/delete"):
            deletes.append(body)
            return route.fulfill(json=dict(ok=True, session=body["session"], stays="The masked copy is deleted."))
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.click("#new-session-btn")
        page.locator("#private-toggle").click()
        expect(page.locator("#modal-box")).to_contain_text("Preparing the masked copy")
        assert len(held) == 1
        page.locator("#modal-box").get_by_role("button", name="Cancel").click()
        expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
        assert deletes == [], deletes
        held[0].fulfill(json=dict(
            session="ps-late", work=work, ready=True, unconfirmed_tables=[], open_columns=[],
            columns=dict(columns=[], tables=[], refused=[], left_out=[]),
            names=dict(open=[], still_there=[], answered=[], unread=[]), report=report))
        for _ in range(40):
            if deletes:
                break
            page.wait_for_timeout(50)
        assert deletes == [{"session": "ps-late"}], deletes
        expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
        expect(page.locator("#welcome-status")).not_to_contain_text("ready")
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_private_headers_are_answered_table_by_table():
    """One table can stay hidden while the headings of another are approved."""
    problems, posts = [], []
    places = [dict(file="liste.csv", sheet=None), dict(file="kitap.xlsx", sheet="Kişiler")]
    waiting = list(places)

    def handler(route):
        path = route.request.url.split("?")[0]
        if "/api/private/" not in path:
            return respond(route)
        body = route.request.post_data_json
        if path.endswith("/delete"):
            return route.fulfill(json=dict(ok=True, session=body["session"]))
        if not path.endswith("/prepare"):
            posts.append((path.rsplit("/", 1)[1], body["tables"]))
            waiting[:] = [place for place in waiting if place not in body["tables"]]
        return route.fulfill(json=dict(
            session="ps-two", work="/private/ps-two/work", ready=not waiting,
            unconfirmed_tables=[dict(place=place, header_row=1, headings=["Ayşe Yılmaz", "1250"]) for place in waiting],
            open_columns=[], columns=dict(columns=[]), names=dict(open=[]), report=dict(written=2)))

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.click("#new-session-btn")
        page.locator("#private-toggle").click()
        box = page.locator("#modal-box")
        expect(box.locator(".private-row")).to_have_count(2)
        liste_row = box.locator(".private-row", has_text="liste.csv")
        kitap_row = box.locator(".private-row", has_text="kitap.xlsx")
        expect(liste_row.locator(".private-heading-chip")).to_have_text(["Ayşe Yılmaz", "1250"])
        expect(liste_row).not_to_have_class(re.compile(r"\bis-excluded\b"))
        expect(liste_row.locator(".private-header-outcome")).to_have_text("Row 1 is shared as column names; table data follows your column rules.")
        expect(kitap_row).not_to_have_class(re.compile(r"\bis-excluded\b"))
        expect(kitap_row.locator(".private-header-outcome")).to_have_text("Row 1 is shared as column names; table data follows your column rules.")
        kitap_row.get_by_role("button", name="Exclude table").click()
        expect(kitap_row).to_have_class(re.compile(r"\bis-excluded\b"))
        expect(kitap_row.locator(".private-header-outcome")).to_have_text("This table is left out of the agent's copy.")
        expect(liste_row).not_to_have_class(re.compile(r"\bis-excluded\b"))
        expect(liste_row.locator(".private-header-outcome")).to_have_text("Row 1 is shared as column names; table data follows your column rules.")
        ratios = page.evaluate("""() => {
            const parse = (s) => {
                const m = s.match(/rgba?\\(([^)]+)\\)/);
                const p = m[1].split(/[\\s,/]+/).filter(Boolean).map(Number);
                return [p[0], p[1], p[2], p.length > 3 ? p[3] : 1];
            };
            const blend = (fg, bg) => [0, 1, 2].map(i => fg[i]*fg[3] + bg[i]*(1 - fg[3])).concat(1);
            const effBg = (el) => {
                const layers = [];
                for (let c = el; c; c = c.parentElement) {
                    const bg = parse(getComputedStyle(c).backgroundColor);
                    if (bg[3] > 0) layers.push(bg);
                }
                return layers.reduceRight((acc, l) => blend(l, acc), [255, 255, 255, 1]);
            };
            const effOp = (el) => {
                let op = 1;
                for (let c = el; c; c = c.parentElement) op *= parseFloat(getComputedStyle(c).opacity);
                return op;
            };
            const lum = (c) => {
                const f = (v) => { v /= 255; return v <= 0.04045 ? v/12.92 : Math.pow((v+0.055)/1.055, 2.4); };
                return 0.2126*f(c[0]) + 0.7152*f(c[1]) + 0.0722*f(c[2]);
            };
            const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x,y)+0.05)/(Math.min(x,y)+0.05); };
            const root = document.documentElement;
            const prev = root.dataset.theme;
            root.classList.add('theme-switching');
            const out = {};
            for (const theme of ['dark', 'light']) {
                root.dataset.theme = theme;
                const chip = document.querySelector('.private-row.is-excluded .private-heading-chip');
                const bg = effBg(chip);
                const raw = parse(getComputedStyle(chip).color);
                const fg = blend([raw[0], raw[1], raw[2], raw[3]*effOp(chip)], bg);
                out[theme] = { ratio: ratio(fg, bg), op: effOp(chip), border: getComputedStyle(chip).borderTopStyle };
            }
            if (prev === undefined) delete root.dataset.theme; else root.dataset.theme = prev;
            root.classList.remove('theme-switching');
            return out;
        }""")
        for theme in ("dark", "light"):
            assert ratios[theme]["op"] == 1, ratios
            assert ratios[theme]["border"] == "dashed", ratios
            assert ratios[theme]["ratio"] >= 4.5, ratios
        kitap_row.get_by_role("button", name="Use headers").click()
        expect(kitap_row).not_to_have_class(re.compile(r"\bis-excluded\b"))
        expect(kitap_row.locator(".private-header-outcome")).to_have_text("Row 1 is shared as column names; table data follows your column rules.")
        kitap_row.get_by_role("button", name="Exclude table").click()
        expect(kitap_row).to_have_class(re.compile(r"\bis-excluded\b"))
        box.get_by_role("button", name="Save answers").click()
        expect(box).to_contain_text("The copy the agent sees")
        assert posts == [("hidden", [places[1]]), ("headers", [places[0]])], posts
        browser.close()
    assert not problems, problems


def test_private_start_switch_on_failure_stays_private():
    """Switching sessions while a private start runs keeps its text out of ordinary sessions."""
    saved, problems = [dict(r) for r in runs], []
    run_posts, deletes, held = [], [], []
    work = "/Users/me/.local/share/dingo/private/ps-switch/work"
    report = dict(written=1, free_text=0, refused=[], left_out=[], unruled=[], counted=[], crossed=[],
                  dropped=[], left=[], replaced={}, other_spelling=0, unclear=0, not_numbers=0,
                  not_searched=0, turned_back=0, unknown=[])

    def handler(route):
        req = route.request
        path = req.url.split("?")[0]
        body = req.post_data_json if req.method == "POST" else None
        if path.endswith("/api/private/prepare"):
            return route.fulfill(json=dict(
                session="ps-switch", work=work, ready=True, unconfirmed_tables=[], open_columns=[],
                columns=dict(columns=[], tables=[], refused=[], left_out=[]),
                names=dict(open=[], still_there=[], answered=[], unread=[]), report=report))
        if path.endswith("/api/private/delete"):
            deletes.append(body)
            return route.fulfill(json=dict(ok=True, session=body["session"], stays="The masked copy is deleted."))
        if req.method == "POST" and path.endswith("/api/runs"):
            run_posts.append(body)
            return held.append(route)
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        page.click("#new-session-btn")
        page.locator("#private-toggle").click()
        page.get_by_role("button", name="Use this copy").click()
        page.fill("#main-input", "Secret prompt")
        page.press("#main-input", "Enter")
        for _ in range(40):
            if held:
                break
            page.wait_for_timeout(50)
        assert len(held) == 1 and len(run_posts) == 1, (held, run_posts)
        assert run_posts[0]["private_session"] == "ps-switch", run_posts
        # Another session is picked while the private start is still waiting.
        page.click('.run-row[data-run-id="zephyr"]')
        expect(page.locator(".run-title")).to_have_text("Zephyr")
        expect(page.locator("#main-input")).not_to_have_value("Secret prompt")
        assert deletes == [], deletes
        held[0].fulfill(status=500, json=dict(error="the provider did not answer", not_sent=True))
        expect(page.locator(".toast", has_text="the provider did not answer")).to_have_count(1)
        expect(page.locator(".run-title")).to_have_text("Zephyr")
        expect(page.locator("#main-input")).not_to_have_value("Secret prompt")
        # A new ordinary draft gets no part of the private text.
        page.click("#new-session-btn")
        expect(page.locator("#welcome-view")).to_be_visible()
        expect(page.locator("#main-input")).to_have_value("")
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
        for _ in range(40):
            if deletes:
                break
            page.wait_for_timeout(50)
        assert deletes == [{"session": "ps-switch"}], deletes
        assert len(run_posts) == 1, run_posts
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_private_draft_never_reaches_an_ordinary_session():
    """No command, button, second message or history entry takes private words to the real folder."""
    saved, problems = [dict(r) for r in runs], []
    posts, held, count = [], [], [0]

    def handler(route):
        path = route.request.url.split("?")[0]
        if route.request.method != "POST":
            return respond(route)
        body = route.request.post_data_json
        if path.endswith("/api/private/prepare"):
            count[0] += 1
            return route.fulfill(json=dict(
                session=f"p{count[0]}", work="/private/work", ready=True, unconfirmed_tables=[], open_columns=[],
                columns=dict(columns=[]), names=dict(open=[]), report=dict(written=1)))
        if path.endswith("/api/private/delete"):
            return route.fulfill(json=dict(ok=True, session=body["session"]))
        if path.endswith(("/api/runs", "/api/workflows/run", "/api/goal")):
            posts.append((path.rsplit("/api/", 1)[1], body))
            return held.append(route)
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-files button")).to_have_count(2)
        box, toggle = page.locator("#main-input"), page.locator("#private-toggle")
        opened = re.compile(r"\bopen\b")

        def prepare():
            toggle.click()
            page.get_by_role("button", name="Use this copy").click()
            expect(toggle).to_have_attribute("aria-pressed", "true")

        def send(text):
            before = len(held)
            box.fill(text)
            box.press("Enter")
            for _ in range(40):
                if len(held) > before:
                    return
                page.wait_for_timeout(50)
            raise AssertionError("nothing was sent")

        page.click("#new-session-btn")
        prepare()
        # The commands and the button that start work in the real folder are refused, and the words stay.
        for command in ("/new", "/spawn", "/goal", "/workflow"):
            box.fill(f"{command} Secret one")
            box.press("Escape")
            box.press("Enter")
            expect(page.locator(".toast", has_text="Turn off Private session first").last).to_be_visible()
            expect(page.locator("#modal-backdrop")).not_to_have_class(opened)
            expect(box).to_have_value(f"{command} Secret one")
        box.fill("Secret one")
        page.evaluate("document.getElementById('run-workflow-btn').click()")
        expect(page.locator("#modal-backdrop")).not_to_have_class(opened)
        assert posts == [], posts

        # A new session starts without the words.
        page.click("#new-session-btn")
        expect(toggle).to_have_attribute("aria-pressed", "false")
        expect(box).to_have_value("")

        # Words of a failed private start do not come back in an ordinary draft.
        prepare()
        send("Secret two")
        held[-1].fulfill(status=500, json=dict(error="the provider did not answer", not_sent=True))
        expect(box).to_have_value("Secret two")
        page.click("#new-session-btn")
        expect(box).to_have_value("")
        for _ in range(3):
            box.press("ArrowUp")
            assert "Secret" not in box.input_value(), box.input_value()
        box.fill("")

        # During the start nothing else takes the composer, and a second text goes to the new session.
        prepare()
        send("Secret three")
        box.fill("Secret four")
        page.click("#new-session-btn")
        page.evaluate("document.querySelector(\"#bot-list .bot-row[data-bot-id='hunter']\").click()")
        expect(page.locator(".toast", has_text="The private session is starting").last).to_be_visible()
        box.press("Enter")
        expect(box).to_have_value("Secret four")
        assert len(posts) == 2, posts
        runs.insert(0, dict(saved[0], id="fresh", name="Private work", project_root="/private/work", status="running",
                            private=True, private_folder="dingo", prompt="Secret three"))
        held[-1].fulfill(json=dict(ok=True, run_id="fresh", left=0))
        expect(page.locator("#run-header .micro-chip")).to_have_text("Private")
        expect(box).to_have_value("Secret four")

        # The arrow keys do not carry the words of the private session into another one.
        box.press("ArrowUp")
        expect(box).to_have_value("Secret three")
        page.click('.run-row[data-run-id="zephyr"]')
        expect(page.locator(".run-title")).to_have_text("Zephyr")
        for key in ("ArrowDown", "ArrowUp", "ArrowUp", "ArrowDown", "ArrowDown", "ArrowDown"):
            box.press(key)
            assert "Secret" not in box.input_value(), (key, box.input_value())
        box.fill("")
        page.click("#new-session-btn")
        expect(toggle).to_have_attribute("aria-pressed", "false")
        expect(box).to_have_value("")
        assert [body.get("private_session") for _, body in posts] == ["p2", "p3"], posts
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def answer_private_setup(page, sent):
    """Lets the private setup of `page` be ready at once, and collects every start in `sent`."""
    def handler(route):
        path = route.request.url.split("?")[0]
        # Other requests can have sound in them.
        if route.request.method != "POST" or not path.endswith(("/api/private/prepare", "/api/private/delete", "/api/runs")):
            return route.fallback()
        body = route.request.post_data_json
        if path.endswith("/api/private/prepare"):
            return route.fulfill(json=dict(
                session="p1", work="/private/work", ready=True, unconfirmed_tables=[], open_columns=[],
                columns=dict(columns=[]), names=dict(open=[]), report=dict(written=1)))
        if path.endswith("/api/private/delete"):
            return route.fulfill(json=dict(ok=True, session=body["session"]))
        sent.append(body)
        return route.fulfill(status=500, json=dict(error="the provider did not answer", not_sent=True))

    page.route("**/api/**", handler)

    def prepare():
        page.click("#private-toggle")
        page.get_by_role("button", name="Use this copy").click()
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "true")

    page.prepare = prepare


def test_private_message_takes_no_meeting():
    """Nothing masks a meeting: a private message refuses it in words, keeps its text and goes out without it."""
    problems, sent = [], []
    draft = "0b0e7a52-6f0d-4c1b-9a53-1f1a2b3c4d5e"
    with sync_playwright() as p:
        browser = launch(p)
        page, asked, _, _ = meeting_desk(browser, problems)
        answer_private_setup(page, sent)
        box, quotes = page.locator("#main-input"), page.locator("#composer-quotes .composer-quote")
        refused = page.locator(".toast", has_text="Attachments cannot be added in a private session")
        forget = lambda: page.evaluate("document.getElementById('toast-host').replaceChildren()")

        # A long meeting that was there before the switch does not go out.
        page.click("#new-session-btn")
        page.attach()
        page.wait_for(asked).fulfill(json=a_meeting(f"1. /data/attachments/{draft}/1.md", parts=2, draft=draft))
        expect(quotes).to_have_count(1)
        page.prepare()
        box.fill("Summarize for Mira")
        box.press("Enter")
        expect(refused).to_have_count(1)
        expect(box).to_have_value("Summarize for Mira")
        expect(quotes).to_have_count(1)
        assert sent == [], sent

        # Neither the menu nor a mention adds one, and what is typed stays.
        quotes.get_by_role("button", name="Remove quote").click()
        forget()
        page.click("#composer-add-btn")
        page.click("#attach-meeting-btn")
        expect(refused).to_have_count(1)
        expect(page.locator(".pop")).to_have_count(0)
        forget()
        box.fill("@Weekly")
        page.locator("#slash-popup .slash-item", has_text="Weekly Sync").click()
        expect(refused).to_have_count(1)
        expect(box).to_have_value("@Weekly")
        assert len(asked) == 1, "the page asked for a meeting"

        box.fill("Summarize for Mira")
        box.press("Enter")
        expect(page.locator(".toast", has_text="the provider did not answer")).to_have_count(1)
        assert sent == [{"project_root": "/work/dingo", "private_session": "p1", "prompt": "Summarize for Mira",
                         "role_name": "alpha", "provider": "claude", "no_review": False}], sent
        browser.close()
    assert not problems, problems


def test_words_from_before_the_switch_stay_with_the_private_session():
    """Text that waited in the new-session box and then went out privately is in no later ordinary draft."""
    problems = []
    with sync_playwright() as p:
        browser = launch(p)
        for ending in ("started", "failed elsewhere", "left"):
            page, _, _, _ = meeting_desk(browser, problems)
            answer_private_setup(page, [])
            starts = []
            page.route("**/api/runs", lambda route: starts.append(route) if route.request.method == "POST" else route.fallback())
            box, vega = page.locator("#main-input"), page.locator('.run-row[data-run-id="vega"]')
            page.click("#new-session-btn")
            box.fill("Secret words")
            vega.click()
            expect(box).to_have_value("")
            page.click("#new-session-btn")
            expect(box).to_have_value("Secret words")
            page.prepare()
            if ending != "left":
                box.press("Enter")
                start = page.wait_for(starts)
                assert start.request.post_data_json["private_session"] == "p1"
            if ending == "started":
                start.fulfill(status=201, json=dict(ok=True, run_id="orion", left=0))
                expect(page.locator(".run-title")).to_have_text("Orion")
            else:
                vega.click()
                expect(page.locator(".run-title")).to_have_text("Vega")
                if ending == "failed elsewhere":
                    start.fulfill(status=500, json=dict(error="the provider did not answer", not_sent=True))
                    expect(page.locator(".toast", has_text="the provider did not answer")).to_have_count(1)
            page.click("#new-session-btn")
            expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
            expect(box, ending).to_have_value("")
            vega.click()
            page.click("#new-session-btn")
            expect(box, ending).to_have_value("")
            page.close()
        browser.close()
    assert not problems, problems


def test_private_dictation_ends_with_its_draft():
    """What is said for a private message never lands in the next ordinary one."""
    problems = []

    def check(page, port):
        keep_errors(page, problems)
        page.route("**/api/dictation", lambda route: route.fulfill(
            json={"available": True, "ready": True} if route.request.method == "GET" else {"text": "Secret words"}))
        page.route("**/api/dictation/live*", lambda route: route.fulfill(json={"text": "Secret words"}))
        answer_private_setup(page, [])
        page.add_init_script(MICROPHONE)
        page.goto(f"http://127.0.0.1:{port}/#bot-editor={ACCESS_KEY}")
        box = page.locator("#main-input")
        page.click("#new-session-btn")
        page.prepare()
        page.click("#dictate-btn")
        expect(page.locator(".live-words span").last).to_have_text("Secret words")
        page.locator('.run-row[data-run-id="vega"]').click()
        expect(page.locator(".run-title")).to_have_text("Vega")
        expect(page.locator("#dictation-sign")).to_be_hidden()
        assert page.evaluate("window.testTrack.readyState") == "ended", "the microphone is still open"
        page.click("#new-session-btn")
        page.wait_for_timeout(500)
        expect(page.locator("#private-toggle")).to_have_attribute("aria-pressed", "false")
        expect(box).to_have_value("")

    # As in test_workspace, headless WebKit does not hear the pretend microphone.
    if engine != "chromium":
        return
    with sync_playwright() as p:
        browser = launch(p)
        dictate(browser, check, 15)
        browser.close()
    assert not problems, problems


def test_private_answer_cancel_and_bot_deletes_copy():
    """Closing or leaving for bot chat while an answer is saved deletes the prepared copy after the answer finishes."""
    saved, problems = [dict(r) for r in runs], []
    report = dict(written=1, free_text=0, refused=[], left_out=[], unruled=[], counted=[], crossed=[],
                  dropped=[], left=[], replaced={}, other_spelling=0, unclear=0, not_numbers=0,
                  not_searched=0, turned_back=0, unknown=[])

    for close_first in (True, False):
        held, deletes = [], []
        sid = "ps-close" if close_first else "ps-bot"
        work = f"/Users/me/.local/share/dingo/private/{sid}/work"
        headers = dict(
            session=sid, work=work, ready=False, open_columns=[],
            unconfirmed_tables=[dict(place=dict(file="liste.csv", sheet=None), header_row=1,
                                     headings=["Yetkili"], confirmed=False, decimal_comma=False, nameless=[])],
            columns=dict(columns=[], tables=[], refused=[], left_out=[]),
            names=dict(open=[], still_there=[], answered=[], unread=[]), report=report)
        columns = dict(
            session=sid, work=work, ready=False, unconfirmed_tables=[], open_columns=["Yetkili"],
            columns=dict(columns=[dict(name="Yetkili", places=[dict(place=dict(file="liste.csv", sheet=None), answer=None, confirmed=True)],
                                       examples=["Zeynep Tuna"], guess="person", default_holds="person")],
                         tables=[], refused=[], left_out=[]),
            names=dict(open=[], still_there=[], answered=[], unread=[]), report=report)

        def handler(route, close_first=close_first, held=held, deletes=deletes, sid=sid, headers=headers, columns=columns):
            req = route.request
            path = req.url.split("?")[0]
            body = req.post_data_json if req.method == "POST" else None
            if path.endswith("/api/private/prepare"):
                return route.fulfill(json=headers)
            if path.endswith("/api/private/headers"):
                return held.append(route)
            if path.endswith("/api/private/delete"):
                deletes.append(body)
                if len(deletes) == 1:
                    return route.fulfill(status=409, json=dict(error="Dingo is still working on the files of this session."))
                return route.fulfill(json=dict(ok=True, session=body["session"], stays="The masked copy is deleted."))
            return respond(route)

        with sync_playwright() as p:
            browser = launch(p)
            page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
            page.set_default_timeout(6000)
            keep_errors(page, problems)
            page.route("**/*", handler)
            page.goto(PRIVATE_LINK)
            expect(page.locator("#run-files button")).to_have_count(2)
            expect(page.locator("#bot-list .bot-row[data-bot-id='hunter']")).to_have_count(1)
            page.click("#new-session-btn")
            page.locator("#private-toggle").click()
            expect(page.locator("#modal-title")).to_have_text("Confirm headers")
            page.locator("#modal-box").get_by_role("button", name="Save answers").click()
            for _ in range(40):
                if held:
                    break
                page.wait_for_timeout(50)
            assert len(held) == 1
            if close_first:
                page.locator("#modal-box").get_by_role("button", name="Close dialog").click()
                expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
                for _ in range(40):
                    if deletes:
                        break
                    page.wait_for_timeout(50)
                assert deletes == [{"session": sid}], deletes
                page.click("#sb-mode-bots")
                page.locator("#bot-list .bot-row[data-bot-id='hunter']").click()
            else:
                page.evaluate("""() => {
                    document.getElementById('sb-mode-bots').click();
                    document.querySelector('#bot-list .bot-row[data-bot-id="hunter"]').click();
                }""")
            expect(page.locator("#bot-chat-empty")).to_be_visible()
            expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
            held[0].fulfill(json=columns)
            for _ in range(60):
                if len(deletes) >= 2:
                    break
                page.wait_for_timeout(50)
            assert deletes == [{"session": sid}, {"session": sid}], deletes
            expect(page.locator("#bot-chat-empty")).to_be_visible()
            expect(page.locator("#modal-backdrop")).not_to_have_class(re.compile(r"\bopen\b"))
            browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems

def test_sidebar_row_update_keeps_nodes_and_focus():
    """Changing one session updates only that row: sibling rows, its avatar and focus stay the same objects."""
    saved = list(runs)
    problems = []
    runs[:] = [
        session("Zephyr", "Main task with agents", status="completed"),
        dict(session("Sub-1", "Child task", status="completed"), parent_run_id="zephyr", role="hunter"),
        session("Aurora", "Second session", status="completed"),
        dict(session("Sub-2", "Second child", status="completed"), parent_run_id="aurora", role="scout"),
        session("Cobalt", "Third session", status="failed"),
    ]
    def handler(route):
        path = route.request.url.split("?")[0]
        if path.endswith("/api/runs"):
            return route.fulfill(json=dict(runs=runs, active_runs=0, total=len(runs)))
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-list .run-row")).to_have_count(4)

        # Case 1: focus stays on the changed row, sibling rows and avatar stay the same DOM objects.
        page.locator('#run-list .run-row[data-run-id="zephyr"]').focus()
        page.evaluate("""() => {
            window.__rows = {};
            document.querySelectorAll('#run-list .run-row').forEach(el => {
                window.__rows[el.getAttribute('data-run-id')] = el;
            });
            window.__changedAvatar = document.querySelector('#run-list .run-row[data-run-id="zephyr"] .dg-av');
            window.__focused = document.activeElement;
        }""")
        runs[0] = dict(runs[0], name="Zephyr Updated", updated_at_ms=runs[0]["updated_at_ms"] + 5000, tokens={"in": 1234, "out": 56})
        expect(page.locator('#run-list .run-row[data-run-id="zephyr"] .run-name')).to_have_text("Zephyr Updated")
        check = page.evaluate("""() => {
            const out = { sameRows: {}, sameAvatar: false, sameFocus: false, activeId: document.activeElement && document.activeElement.getAttribute('data-run-id') };
            document.querySelectorAll('#run-list .run-row').forEach(el => {
                const id = el.getAttribute('data-run-id');
                out.sameRows[id] = window.__rows[id] === el;
            });
            out.sameAvatar = window.__changedAvatar === document.querySelector('#run-list .run-row[data-run-id="zephyr"] .dg-av');
            out.sameFocus = window.__focused === document.activeElement;
            return out;
        }""")
        assert check["sameRows"] == {"zephyr": True, "sub-1": True, "aurora": True, "cobalt": True}, check
        assert check["sameAvatar"], check
        assert check["sameFocus"], check

        # Case 2: focus stays on the twist button of the changed row too.
        page.locator('#run-list .run-row[data-run-id="zephyr"] .twist-btn').focus()
        page.evaluate("""() => {
            window.__focusedTwist = document.activeElement;
            window.__auroraRow = document.querySelector('#run-list .run-row[data-run-id="aurora"]');
            window.__changedAvatar2 = document.querySelector('#run-list .run-row[data-run-id="zephyr"] .dg-av');
        }""")
        runs[0] = dict(runs[0], name="Zephyr Again", updated_at_ms=runs[0]["updated_at_ms"] + 5000, tokens={"in": 2345, "out": 78})
        expect(page.locator('#run-list .run-row[data-run-id="zephyr"] .run-name')).to_have_text("Zephyr Again")
        check2 = page.evaluate("""() => ({
            sameTwist: window.__focusedTwist === document.activeElement,
            sameAurora: window.__auroraRow === document.querySelector('#run-list .run-row[data-run-id="aurora"]'),
            sameAvatar: window.__changedAvatar2 === document.querySelector('#run-list .run-row[data-run-id="zephyr"] .dg-av'),
        })""")
        assert check2["sameTwist"], check2
        assert check2["sameAurora"], check2
        assert check2["sameAvatar"], check2

        # Case 3: focus stays on an UNSELECTED row's twist button through both poll updates and toggling it.
        unselected_twist = page.locator('#run-list .run-row[data-run-id="aurora"] .twist-btn')
        unselected_twist.focus()
        page.evaluate("""() => {
            window.__unselectedTwist = document.activeElement;
        }""")
        runs[0] = dict(runs[0], name="Zephyr Third", updated_at_ms=runs[0]["updated_at_ms"] + 5000, tokens={"in": 3456, "out": 89})
        expect(page.locator('#run-list .run-row[data-run-id="zephyr"] .run-name')).to_have_text("Zephyr Third")
        assert page.evaluate("() => window.__unselectedTwist === document.activeElement"), "unselected twist lost focus on poll"
        # Use Enter because macOS WebKit focuses the parent treeitem on mouse click of a button.
        unselected_twist.press("Enter")
        expect(page.locator('#run-list .run-row[data-run-id="sub-2"]')).to_have_count(1)
        assert page.evaluate("() => window.__unselectedTwist === document.activeElement"), "unselected twist lost focus on toggle"

        # Case 4: with its last agent gone the count button goes too, and the row takes the focus.
        runs[:] = [r for r in runs if r["id"] != "sub-2"]
        expect(unselected_twist).to_have_count(0)
        expect(page.locator('#run-list .run-row[data-run-id="aurora"]')).to_be_focused()
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_sidebar_says_when_its_script_did_not_arrive():
    """Without ui.js the list offers a reload, the rest of the page works, and the reload brings the sessions."""
    saved = list(runs)
    problems, lost = [], [True]
    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", respond)
        page.route("**/ui.js", lambda route: route.abort() if lost[0] else respond(route))
        page.goto(PRIVATE_LINK)
        expect(page.locator("#run-list")).to_contain_text("Sessions could not be loaded")
        page.click("#new-session-btn")
        reload = page.locator("#run-list").get_by_role("button", name="Reload")
        reload.focus()
        runs[0] = dict(runs[0], updated_at_ms=runs[0]["updated_at_ms"] + 5000)
        with page.expect_response(re.compile(r"/api/runs(\?|$)")):
            refresh(page)
        page.wait_for_timeout(100)
        expect(reload).to_be_focused()
        lost[0] = False
        reload.click()
        expect(page.locator('#run-list [data-run-id="vega"]')).to_be_visible()
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def test_sidebar_state_sync_keeps_svelte_in_sync():
    """In-place state sync (e.g. clicking Stop) must go through Svelte so later updates never stall."""
    saved = list(runs)
    problems = []
    runs[:] = [
        session("Zephyr", "Live task", status="running"),
        session("Aurora", "Other session", status="completed"),
    ]
    cancel_posts = []
    held_cancel = []

    def handler(route):
        req = route.request
        path = req.url.split("?")[0]
        if path.endswith("/api/runs"):
            return route.fulfill(json=dict(runs=runs, active_runs=sum(1 for r in runs if r["status"] == "running"), total=len(runs)))
        if path.endswith("/api/runs/zephyr/cancel") and req.method == "POST":
            cancel_posts.append(path)
            held_cancel.append(route)
            return
        return respond(route)

    with sync_playwright() as p:
        browser = launch(p)
        page = browser.new_page(viewport={"width": 1360, "height": 860}, reduced_motion="reduce")
        page.set_default_timeout(6000)
        keep_errors(page, problems)
        page.route("**/*", handler)
        page.goto(PRIVATE_LINK)

        state_el = page.locator('#run-list [data-run-state="zephyr"]')
        expect(state_el).to_have_text(re.compile(r"^(Working|Writing)$"))
        expect(state_el).to_have_class("run-state busy")
        page.evaluate("""() => {
            window.__stateTextNode = document.querySelector('#run-list [data-run-state="zephyr"]').firstChild;
        }""")

        # Clicking Stop calls doCancel -> syncDingoAvatarStates() before /api/runs finishes.
        page.locator("#main-stop-btn").click()
        expect(state_el).to_have_text("Stopping")
        for _ in range(40):
            if held_cancel:
                break
            page.wait_for_timeout(50)
        assert len(cancel_posts) == 1, cancel_posts
        runs[0] = dict(runs[0], status="cancelled", updated_at_ms=runs[0]["updated_at_ms"] + 5000)
        held_cancel.pop().fulfill(json=dict(ok=True))

        # After cancel resolves, the real poll updates status to cancelled.
        expect(state_el).to_have_text("Stopped")
        expect(state_el).to_have_class("run-state")
        same_text_node = page.evaluate("""() =>
            window.__stateTextNode === document.querySelector('#run-list [data-run-state="zephyr"]').firstChild
        """)
        assert same_text_node, "syncDingoAvatarStates replaced Svelte's text node"

        # Transitioning back to failed and completed must continue updating the visible text and class.
        runs[0] = dict(runs[0], status="failed", updated_at_ms=runs[0]["updated_at_ms"] + 5000)
        expect(state_el).to_have_text("Failed")
        expect(state_el).to_have_class("run-state bad")
        runs[0] = dict(runs[0], status="completed", updated_at_ms=runs[0]["updated_at_ms"] + 5000)
        expect(state_el).to_have_text(re.compile(r"^(Done|\d+[smhd])$"))
        expect(state_el).to_have_class("run-state")
        browser.close()
    runs[:] = saved
    forget_requests()
    assert not problems, problems


def main(words):
    """Runs the tests in the named engines, or in both, each engine in its own process."""
    global engine
    asked = [word for word in words if word not in ENGINES]
    engines = [name for name in ENGINES if name in words] or ENGINES
    if len(engines) > 1:
        # Each engine needs fresh sessions and settings after test_workspace.
        for name in engines:
            subprocess.run([sys.executable, __file__, name, *asked], check=True)
        return
    engine = engines[0]
    tests = [run for name, run in globals().items() if name.startswith("test_")
             and (not asked or any(word in name for word in asked))]
    # It leaves its sessions and settings behind, so it comes last.
    tests.sort(key=lambda run: run is test_workspace)
    assert tests, f"no test has one of these words: {asked}"
    for run in tests:
        began = time.monotonic()
        run()
        print(f"{engine}: {run.__name__} passed in {time.monotonic() - began:.0f} s", flush=True)


if __name__ == "__main__":
    main(sys.argv[1:])
