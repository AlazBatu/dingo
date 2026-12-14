"""Browser smoke test. Run with Python Playwright and a local Chromium install.

Every request is intercepted. No real sessions, messages or Git operations.
"""

import re
import time
from pathlib import Path
from playwright.sync_api import sync_playwright, expect

HTML = Path(__file__).resolve().parents[1] / "src/web/index.html"
NOW = int(time.time() * 1000)


def session(name, prompt, status="completed", parent=None, project="dingo"):
    return dict(
        id=name.lower(), name=name, prompt=prompt, project_root="/work/" + project,
        status=status, worker="codex", role="worker" if parent else "orchestrator",
        parent_run_id=parent, branch="dingo/" + name.lower(), base_branch="main",
        routing=dict(worker="codex", model="gpt-6.3-astra", effort="high"),
        created_at_ms=NOW-480000, updated_at_ms=NOW-60000,
        tokens={"in": 17328, "out": 2403},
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
    dict(seq=i, role="user" if e.get("user") else "orchestrator",
         event=e, created_at_ms=NOW-(len(history)-i)*12000)
    for i, e in enumerate(history, 1)
]
posts, errors, patches, validate_calls = [], [], [], []
pending_approvals = []
status_state = dict(daemon_stale=False, active_runs=0, update_available=False)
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
    dict(id="plan", role="planner", prompt_template="Plan {task}", depends_on=[],
         worker=None, no_review=True, isolated=False),
    dict(id="build", role="worker", prompt_template="Use {dep.plan}", depends_on=["plan"],
         worker="codex", no_review=False, isolated=True),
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
    ],
)
memories_state = [
    dict(
        id=1,
        project_root="/work/dingo",
        run_id="zephyr",
        kind="decision",
        title="Reconnect safety rule",
        body="Always keep message_id stable across retries.",
        tags=["queue"],
        files=["crates/dingo-cli/src/web.rs"],
        pinned=True,
        created_at_ms=NOW - 60_000,
        updated_at_ms=NOW - 30_000,
        source_run=dict(id="zephyr", name="Zephyr", role="orchestrator", status="completed", prompt_preview="Reconnect"),
    )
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


def respond(route):
    request = route.request
    url = request.url
    path = url.split("?")[0]
    data = {}
    if path.endswith("/"):
        return route.fulfill(path=HTML, content_type="text/html")
    if "/api/attachments/zephyr/abc123.png" in path:
        png = bytes.fromhex(
            "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
            "0000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082"
        )
        return route.fulfill(body=png, content_type="image/png")
    if request.method == "POST":
        payload = request.post_data_json
        if path.endswith("/workflows/validate"):
            spec = (payload or {}).get("spec") or payload or {}
            validate_calls.append(spec)
            data = validate_workflow_spec(spec)
            return route.fulfill(json=data)
        posts.append((path, payload))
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
        if path.endswith("/settings"):
            rm = payload.get("role_model") or {}
            if rm.get("role") in (None, "orchestrator"):
                runs[1]["routing"]["model"] = rm.get("model")
                if rm.get("worker"):
                    runs[1]["routing"]["worker"] = rm.get("worker")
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
    elif path.endswith("/memory"):
        data = dict(project_root="/work/dingo", memories=memories_state)
    elif path.endswith("/maintenance"):
        data = dict(
            project_root="/work/dingo",
            config_path="/work/dingo/.dingo/maintenance.toml",
            has_config=False,
            items=maintenance_state,
            history=[],
        )
    elif path.endswith("/skills"):
        data = skills_state
    elif path.endswith("/files"):
        data = dict(files=["crates/dingo-cli/src/web.rs", "crates/dingo-core/src/hooks.rs", "docs/backlog.md"])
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
                    pending_approvals=pending_approvals, **status_state)
    elif path.endswith("/config"):
        data = dict(
            workflows=[dict(name="sample", description=workflow["spec"]["description"],
                            dependencies=[dict(id=s["id"], role=s["role"], needs=s["depends_on"])
                                          for s in workflow["spec"]["steps"]])],
            workers=["codex", "claude", "opencode", "ollama"],
            role_routing=dict(
                orchestrator=dict(worker="codex", model="gpt-6.3-astra"),
                worker=dict(worker="codex", model=None),
                reviewer=dict(worker="claude", model=None),
                planner=dict(worker="codex", model=None),
            ),
            souls=[
                dict(name="deepdiver", label="Deepdiver", tagline="Root-cause investigation",
                     triggers=["derinlemesine", "deep dive"], effort="high", risk="balanced",
                     source="built-in", instructions="Investigate thoroughly before editing."),
                dict(name="sprinter", label="Sprinter", tagline="Fast minimal diff",
                     triggers=["hemen yap", "fast"], effort="low", risk="conservative",
                     source="built-in", instructions="Keep the diff minimal."),
            ],
        )
    elif path.endswith("/providers"):
        data = dict(providers=[
            dict(id="codex", label="Codex CLI", available=True, status="Logged in · gpt-6.3-astra", live=True, models=["gpt-6.3-astra", "gpt-6-luna"]),
            dict(id="claude", label="Claude CLI", available=True, status="Logged in · CLI ready", live=False, models=["claude-opus-5-5", "claude-sonnet-5-5"]),
            dict(id="opencode", label="OpenCode CLI", available=True, status="Live · 2 models", live=True, models=["opencode-go/gpt-6-luna", "opencode-go/gemini-4-argon"]),
            dict(id="ollama", label="Ollama Local", available=False, status="Not running", live=False, models=["llama3.3"]),
        ])
    elif path.endswith("/events"):
        if "after=" in url:
            after_seq = int(url.split("after=", 1)[1].split("&", 1)[0])
            data = dict(events=[e for e in events if e["seq"] > after_seq])
        else:
            data = dict(events=events)
    elif path.endswith("/workflow"):
        if "/runs/zephyr/workflow" in path:
            data = dict(workflow=dict(
                id="wf-live-1",
                workflow_name="council",
                task="Verify reconnects",
                status="running",
                created_at_ms=NOW - 10_000,
                finished_at_ms=None,
                steps=[
                    dict(step_id="plan", role="planner", depends_on=[], wave=0, ord=0,
                         status="completed", run_id="terra",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 9_800, finished_at_ms=NOW - 7_800,
                         wait_ms=200, run_ms=2_000, error=None),
                    dict(step_id="audit_a", role="reviewer", depends_on=["plan"], wave=1, ord=1,
                         status="completed", run_id="aegis",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 7_600, finished_at_ms=NOW - 4_600,
                         wait_ms=2_400, run_ms=3_000, error=None),
                    dict(step_id="audit_b", role="reviewer", depends_on=["plan"], wave=1, ord=2,
                         status="running", run_id="atlas",
                         queued_at_ms=NOW - 10_000, started_at_ms=NOW - 7_500, finished_at_ms=None,
                         wait_ms=2_500, run_ms=7_500, error=None),
                    dict(step_id="merge", role="worker", depends_on=["audit_a", "audit_b"], wave=2, ord=3,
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
                suggested_tags=["retrospective", "reconnect"],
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
                dict(key="orchestrator", label="orchestrator", runs=1, input_tokens=30_000, output_tokens=8_000, cache_read_tokens=5_000, cache_write_tokens=1_000, total_tokens=44_000, estimated_usd=0.95),
            ],
            by_worker=[
                dict(key="codex", label="codex", runs=2 if is_proj else 5, input_tokens=45_000, output_tokens=12_000, cache_read_tokens=8_000, cache_write_tokens=1_500, total_tokens=66_500, estimated_usd=1.42 if is_proj else 3.85),
            ],
            top_runs=[
                dict(run_id="zephyr", display_name="Zephyr", project_root="/work/dingo", worker="codex", model="gpt-6.3-astra", role_name="orchestrator", input_tokens=30_000, output_tokens=8_000, cache_read_tokens=5_000, cache_write_tokens=1_000, estimated_usd=0.95, pricing_source="model_match"),
            ],
        )
    elif path.endswith("/performance"):
        is_proj = "project_root=" in url
        data = dict(
            total_runs=2 if is_proj else 5,
            by_task_and_agent=[
                dict(key="bugfix:codex:gpt-6.3-astra", worker="codex", model="gpt-6.3-astra", task_kind="bugfix", total_runs=2 if is_proj else 4, succeeded_runs=2 if is_proj else 3, failed_runs=0 if is_proj else 1, cancelled_runs=0, success_rate=1.0 if is_proj else 0.75, avg_duration_ms=14_000, median_duration_ms=12_500, avg_tokens=18_500, avg_estimated_usd=0.71, composite_score=91.4 if is_proj else 78.2),
            ],
            by_agent=[
                dict(key="codex:gpt-6.3-astra", worker="codex", model="gpt-6.3-astra", task_kind="all", total_runs=2 if is_proj else 5, succeeded_runs=2 if is_proj else 4, failed_runs=0 if is_proj else 1, cancelled_runs=0, success_rate=1.0 if is_proj else 0.8, avg_duration_ms=15_000, median_duration_ms=13_000, avg_tokens=20_000, avg_estimated_usd=0.75, composite_score=90.0 if is_proj else 82.0),
            ],
        )
    elif path.endswith("/diff"):
        if "summary=1" in url:
            data = dict(files=files)
        else:
            patches.append(path)
            data = dict(diff=patch)
    route.fulfill(json=data)


def check_workflow(page):
    page.click("#run-workflow-btn")
    expect(page.locator("#wf-preview")).to_contain_text("After plan")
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
    page.get_by_label("Step 1 role").fill("reviewer")
    expect(page.locator(".wf-role-hint").first).to_have_text("Shows as Watchdog")
    # A custom role keeps its own name in the editor instead of becoming a built-in label.
    page.get_by_label("Step 1 role").fill("sonnet-worker")
    expect(page.locator(".wf-role-hint").first).to_have_text("")
    page.get_by_label("Step 1 role").fill("reviewer")
    assert page.locator('#wf-role-options option[value="orchestrator"]').get_attribute("label") == "Alpha"
    expect(page.get_by_label("Step 2 prompt template")).to_have_value("Use {dep.prepare}")
    page.get_by_test_id("workflow-add-step").click()
    page.get_by_label("Step 3 prompt template").fill("Review {prev_outputs}")
    page.get_by_label("Step 3 dependencies").select_option(["prepare", "build"])
    page.get_by_test_id("workflow-save").click()
    expect(page.get_by_test_id("workflow-save")).to_have_text("Save changes")
    path, saved = posts.pop()
    assert path.endswith("/workflows/sample/save")
    steps = saved["spec"]["steps"]
    assert steps[0]["role"] == "reviewer"
    assert steps[1]["depends_on"] == ["prepare"] and steps[1]["isolated"]
    assert steps[1]["worker"] == "codex" and not steps[1]["no_review"]
    assert steps[2]["depends_on"] == ["prepare", "build"]
    page.click("#wf-tab-run")
    expect(page.locator("#wf-task")).to_have_value("Prepare release")
    expect(page.locator("#wf-preview")).to_contain_text("After prepare, build")
    page.click("#wf-tab-edit")
    page.get_by_test_id("workflow-restore-1").click()
    page.get_by_test_id("workflow-cancel-restore").click()
    assert not posts
    page.get_by_test_id("workflow-restore-1").click()
    page.get_by_test_id("workflow-confirm-restore").click()
    expect(page.get_by_label("Workflow description")).to_have_value("Plan then build")
    assert posts.pop()[0].endswith("/workflows/sample/revert")
    expect(page.locator(".wf-step")).to_have_count(2)
    page.set_viewport_size({"width": 320, "height": 775})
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
    page.set_viewport_size({"width": 1440, "height": 900})
    page.click("#wf-tab-run")
    expect(page.locator("#wf-preview")).to_contain_text("After plan")
    page.get_by_test_id("workflow-run").click()
    expect(page.locator("#modal-box")).to_be_hidden()
    path, run = posts.pop()
    assert path.endswith("/workflows/run") and run["workflow_name"] == "sample"
    assert run["task"] == "Prepare release" and run["project_root"] == "/work/dingo"


def check_approval_badge(page):
    badge = page.locator(".session-approval-badge")
    expect(badge).to_have_count(0)
    pending_approvals.append(dict(request_id="req-1", run_id="terra", tool_name="bash",
                                  summary="Allow this Codex command outside its sandbox once?",
                                  input_preview='{"command":"docker ps","cwd":"/work/dingo"}'))
    page.keyboard.press("r")
    # Terra sits under collapsed Zephyr: the badge rolls up onto the parent row.
    zephyr = page.locator('.run-row[data-run-id="zephyr"]')
    expect(zephyr).to_have_attribute("data-pending-approvals", "1")
    expect(zephyr.locator(".session-approval-badge")).to_have_text("\u26a0 Approval")
    expect(page.locator('.run-row[data-run-id="terra"]')).to_have_count(0)
    pending_approvals.append(dict(request_id="req-2", run_id="atlas", tool_name="write",
                                  summary="edit file"))
    page.keyboard.press("r")
    expect(zephyr).to_have_attribute("data-pending-approvals", "2")
    expect(zephyr.locator(".session-approval-badge")).to_have_text("\u26a0 Approval (2)")
    # Expanded, each badge moves onto the row that owns the request.
    zephyr.locator(".twist-btn").click()
    expect(zephyr.locator(".session-approval-badge")).to_have_count(0)
    expect(page.locator('.run-row[data-run-id="terra"] .session-approval-badge')).to_have_count(1)
    expect(page.locator('.run-row[data-run-id="atlas"]')).to_have_attribute("data-pending-approvals", "1")
    zephyr.locator(".twist-btn").click()
    bar = page.locator("#approvals-bar")
    expect(bar.locator("pre")).to_contain_text("docker ps")
    for request_id, label in [("req-1", "Approve"), ("req-2", "Deny")]:
        with page.expect_response(lambda response: response.url.endswith("/approvals/" + request_id)):
            bar.get_by_role("button", name=label, exact=True).first.click()
        assert posts.pop() == ("http://localhost/api/approvals/" + request_id, {"approved": label == "Approve"})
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
    queued = get("#composer-queue-list li")
    expect(queued).to_have_count(1)
    expect(queued.first).to_contain_text("> " + quote_text)
    expect(queued.first).to_contain_text("> daemon restarts")
    expect(queued.first).to_contain_text("Bunu retry testinde kontrol et")
    expect(queued.first).to_contain_text("Quoted reply")
    queued.first.get_by_text("Remove").click()
    expect(get("#composer-queue")).to_be_hidden()

    # Quote + note alone can be queued even when #main-input is empty.
    select_quote_text(user_body, "daemon restarts")
    note_inp.fill("Sadece alıntı notu")
    note_inp.press("Enter")
    expect(quotes.locator(".composer-quote")).to_have_count(1)
    page.click("#main-send-btn")
    expect(quotes).to_be_hidden()
    expect(queued).to_have_count(1)
    expect(queued.first).to_contain_text("Sadece alıntı notu")
    queued.first.get_by_text("Remove").click()
    expect(get("#composer-queue")).to_be_hidden()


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
        dict(seq=i, role="user" if i % 20 == 0 else "orchestrator",
             event=dict(type="text_delta", text=f"Message {i} "), created_at_ms=NOW)
        for i in range(1, 2001)
    ]
    page.route(path, lambda r: r.fulfill(json={"events": [] if "after=" in r.request.url else long_chat}))
    page.click("#refresh-btn")
    last = get("#timeline .msg").last
    expect(last).to_contain_text("Message 2000")
    expect(last).to_be_in_viewport()
    page.click('[data-evfilter="errors"]')
    expect(get("#timeline")).to_contain_text("No results for this filter.")
    page.click("#new-session-btn")
    page.unroute(path)
    page.route(path, offline)
    page.click('[data-run-id="vega"]')
    expect(get('[data-evfilter="all"]')).to_have_attribute("aria-pressed", "true")
    expect(last).to_contain_text("Message 2000")
    expect(last).to_be_in_viewport()
    page.unroute(path)
    page.click('[data-run-id="zephyr"]')
    expect(get("#floating-todo")).to_be_visible()


def test_workspace():
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        page = browser.new_page(viewport={"width": 1440, "height": 900})
        page.set_default_timeout(4000)
        page.on("pageerror", lambda e: errors.append(str(e)))
        page.on("console", lambda m: errors.append(m.text) if m.type in ("error", "warning") else None)
        page.route("**/*", respond)
        page.goto("http://localhost/")
        get = page.locator
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get(".file-link")).to_have_count(2)
        # Quota & Usage modal surfaces per-provider remaining % and local token usage.
        page.click("#quota-btn")
        expect(get("#modal-box")).to_contain_text("18% left")
        expect(get("#modal-box")).to_contain_text("Gemini 4 Hydrogen · 80%")
        page.keyboard.press("Escape")
        expect(get("#modal-box")).to_be_hidden()
        # Left Backlog rail supports multi-select into composer; right Floating Todo tracks update_steps.
        page.set_viewport_size({"width": 1820, "height": 900})
        expect(get("#backlog-rail")).to_be_visible()
        expect(get("#backlog-rail")).to_contain_text("Cost Dashboard")
        expect(get("#floating-todo")).to_be_visible()
        expect(get("#floating-todo")).to_contain_text("Build Quota modal")
        expect(get("#floating-todo")).to_contain_text("1/3")
        check_chat_restore(page)
        get("#backlog-rail .rail-item").nth(0).click()
        expect(get("#main-input")).to_have_value("Backlog maddesini uygula: Cost Dashboard")
        get("#backlog-rail .rail-item").nth(1).click()
        expect(get("#main-input")).to_have_value("Şu backlog maddelerini uygula:\n- Cost Dashboard\n- Command Palette")
        get("#backlog-rail .rail-toggle").filter(has_text="Clear").click()
        expect(get("#main-input")).to_have_value("")
        page.set_viewport_size({"width": 1440, "height": 900})
        # Top header has no redundant Cancel button; Stop lives in the composer.
        expect(get("#run-header .action-btn.danger")).to_have_count(0)
        # Active run with empty composer shares the icon-only send/queue button as Stop; typing switches to Queue.
        expect(get("#main-send-btn")).to_have_attribute("data-mode", "stop")
        expect(get("#main-send-btn")).to_have_text("")
        expect(get("#main-send-btn")).to_have_attribute("aria-label", "Cancel active run")
        get("#main-input").fill("next step")
        expect(get("#main-send-btn")).to_have_attribute("data-mode", "queue")
        expect(get("#main-send-btn")).to_have_text("")
        expect(get("#main-send-btn")).to_have_attribute("aria-label", "Queue message")
        get("#main-input").fill("")
        expect(get("#main-send-btn")).to_have_attribute("data-mode", "stop")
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
        page.click("#refresh-btn")
        expect(get("#timeline .tl-meta.tl-compacting")).to_contain_text("compacting context")
        events.pop()
        page.click("#refresh-btn")
        check_workflow(page)
        check_approval_badge(page)
        check_quotes(page)
        # A hyphenated name links only itself; a shorter agent name must not leak in.
        hyphen = get("#timeline .msg").filter(has_text="Aegis-2 finished the audit")
        expect(hyphen.locator(".agent-chip")).to_have_count(1)
        expect(hyphen.locator(".agent-chip")).to_have_text("Aegis-2 ↗")
        # Turkish possessive suffix and an exact mention each link their own agent.
        suffix = get("#timeline .msg").filter(has_text="Aegis'in notu hazır")
        expect(suffix.locator(".agent-chip")).to_have_count(2)
        expect(suffix.locator(".agent-chip").filter(has_text="Aegis")).to_have_text("Aegis ↗")
        expect(suffix.locator(".agent-chip").filter(has_text="Terra")).to_contain_text("Terra")
        page.keyboard.press("Control+k")
        page.fill("#modal-box input", "daemon restarts")
        page.press("#modal-box input", "Enter")
        expect(get("#timeline .msg:focus")).to_contain_text("daemon restarts")
        # Pressing ArrowDown while reading a focused message must not switch sessions.
        page.keyboard.press("ArrowDown")
        expect(get(".run-title")).to_have_text("Zephyr")
        assert not patches
        expect(get("#team .member")).to_have_count(5)
        get(".team-more").click()
        expect(get("#team .member")).to_have_count(6)
        page.click('.member[data-run="atlas"]')
        expect(get("#subagent-chat-head")).to_contain_text("Atlas")
        expect(get(".run-title")).to_have_text("Zephyr")
        expect(get("#conn-hash")).to_have_text("· 629a8a8")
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
        # User message Reuse fills composer without sending.
        get('.msg-user .reuse-text').first.click()
        expect(get("#main-input")).to_have_value("Make queued messages survive a reconnect.")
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
        page.click("#map-mode-graph")
        expect(get("#map-hide-failed-btn")).to_be_visible()
        expect(get("#map-hide-failed-btn")).to_have_text("Show failed")
        get("#map-hide-failed-btn").click()
        expect(get("#map-hide-failed-btn")).to_have_text("Hide failed")
        get("#map-hide-failed-btn").click()
        expect(get("#map-hide-failed-btn")).to_have_text("Show failed")
        expect(get("#map-nodes .wf-wave-lane")).to_have_count(3)
        expect(get('.wf-wave-lane[data-wf-wave="2"] .wf-wave-head')).to_contain_text("2 parallel")
        expect(get("#map-nodes .scent-territory")).to_have_count(2)
        expect(get('.map-node[data-wf-step="audit_a"] .scent-role')).to_have_text("WATCHDOG")
        expect(get('.map-node[data-wf-step="plan"] .scent-role')).to_have_text("SCOUT")
        expect(get('.map-node[data-wf-step="merge"] .scent-role')).to_have_text("HUNTER")
        expect(get("#map-nodes")).not_to_contain_text("ORCHESTRATOR")
        expect(get("#map-nodes .map-node[data-wf-step]")).to_have_count(4)
        expect(get("#map-edges path[data-from][data-to]")).to_have_count(4)
        expect(get('.map-node[data-wf-step="merge"]')).to_contain_text("after audit_a, audit_b")
        expect(get('.map-node[data-wf-step="audit_a"] .wf-ratio-track')).to_have_count(1)
        expect(get('.map-node[data-wf-step="audit_a"] .wf-timing-pill.is-wait')).to_contain_text("wait 2.4s")
        expect(get('.map-node[data-wf-step="audit_a"] .wf-timing-pill.is-run')).to_contain_text("run 3s")
        page.click("#map-mode-timeline")
        expect(get(".wf-timeline-legend")).to_contain_text("council")
        expect(get("#swimlane-wrap .swimlane-row[data-wf-step]")).to_have_count(4)
        expect(get('.swimlane-row[data-wf-step="audit_a"] [data-segment="wait"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="audit_a"] [data-segment="run"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="merge"] [data-segment="wait"]')).to_have_count(1)
        expect(get('.swimlane-row[data-wf-step="merge"] [data-segment="run"]')).to_have_count(0)
        page.click("#map-mode-list")
        get(".file-link").last.click()
        expect(get(".diff-file-head:focus")).to_contain_text("docs/web-ui.md")
        assert patches and all(path.endswith("/zephyr/diff") for path in patches)
        # ArrowDown while focused on a diff file header must not hijack session selection.
        page.keyboard.press("ArrowDown")
        expect(get(".run-title")).to_have_text("Zephyr")
        # Idle refresh while on Diff tab must not redundantly re-fetch full patch.
        patch_count = len(patches)
        page.click("#refresh-btn")
        assert len(patches) == patch_count, f"unexpected redundant diff fetch: {patches}"
        page.click("#tab-chat")
        page.click("#tab-skills")
        expect(get("#skills-shell")).to_contain_text("impeccable")
        pack = get('#skills-shell .skill-pack[data-pack="mattpocock-skills"]')
        expect(pack).to_contain_text("2 skills")
        expect(pack.locator(".skill-pack-body")).to_be_hidden()
        pack.get_by_role("button", name="Disable all in mattpocock-skills").click()
        assert set(posts.pop()[1]["disabled"]) == {"tdd", "grilling"}
        expect(pack).to_contain_text("All disabled")
        pack.get_by_role("button", name="Pin all in mattpocock-skills").click()
        saved_pin = posts.pop()[1]
        assert set(saved_pin["pinned"]) >= {"impeccable", "tdd", "grilling"}
        assert saved_pin["disabled"] == []
        expect(get("#count-skills")).to_have_text("3")
        pack.get_by_role("button", name="Unpin all in mattpocock-skills").click()
        posts.pop()
        expect(get("#count-skills")).to_have_text("1")
        pack.locator(".skill-pack-toggle").click()
        expect(pack.locator(".skill-pack-body")).to_be_visible()
        expect(pack.locator(".skill-row")).to_have_count(2)
        get("#skills-shell .skill-row", has_text="poteto-mode").get_by_role("button", name="Pin").click()
        expect(get("#count-skills")).to_have_text("2")
        page.click("#skills-preview-btn")
        expect(get("#skills-prompt-preview")).to_be_visible()
        expect(get("#skills-prompt-preview")).to_contain_text("poteto-mode")
        posts.pop()
        page.click("#tab-chat")
        page.fill("#main-input", "draft")
        page.click("#new-session-btn")
        expect(get("#main-input")).to_be_focused()
        expect(get("#main-input")).to_have_value("")
        page.fill("#main-input", "new draft")
        with page.expect_response(lambda r: "/api/runs?" in r.url):
            page.click("#refresh-btn")
        expect(get("#welcome-view")).to_be_visible()
        expect(get("#main-input")).to_have_value("new draft")
        assert not posts
        page.click('[data-run-id="zephyr"]')
        expect(get("#main-input")).to_have_value("draft")
        page.click('[data-run-id="vega"]')
        expect(get("#main-input")).to_have_value("")
        page.click('[data-run-id="zephyr"]')
        expect(get("#main-input")).to_have_value("draft")
        expect(get("#timeline .msg-assistant .msg-meta .who.agent").first).to_have_text("Alpha")
        expect(get("#timeline")).to_contain_text("Alpha · codex / gpt-6.3-astra")
        expect(get("#timeline")).not_to_contain_text("Orchestrator")
        page.click("#recipient")
        expect(get("#pack-drawer")).to_be_visible()
        expect(get("#modal-box")).to_be_hidden()
        packDrawer = get("#pack-drawer")
        expect(packDrawer.locator('[data-pack-role="orchestrator"] .pack-role-name')).to_have_text("Alpha")
        expect(packDrawer.locator('[data-pack-role="worker"] .pack-role-name')).to_have_text("Hunter")
        expect(packDrawer.locator('[data-pack-role="planner"] .pack-role-name')).to_have_text("Scout")
        expect(packDrawer.locator('[data-pack-role="reviewer"] .pack-role-name')).to_have_text("Watchdog")
        expect(packDrawer).not_to_contain_text("Orchestrator")
        expect(get("#pack-drawer .pack-chip.is-available")).to_have_count(3)
        expect(get("#pack-drawer")).to_contain_text("+1 unavailable")
        get('#pack-drawer .pack-role-card[data-pack-role="worker"]').click()
        get("#pack-drawer .pack-chip", has_text="opencode").click()
        expect(get('#pack-drawer .pack-role-card[data-pack-role="worker"]')).to_contain_text("Modified")
        get('#pack-drawer .pack-role-card[data-pack-role="orchestrator"]').click()
        expect(get('#pack-drawer .pack-role-card[data-pack-role="worker"]')).to_contain_text("opencode")
        page.fill("#pack-model-input", "next-model")
        expect(get("#pack-apply-btn")).to_contain_text("Apply 2 changes")
        page.click("#pack-apply-btn")
        expect(get("#pack-drawer")).to_be_hidden()
        expect(get("#recipient")).to_contain_text("next-model")
        saved_batch = [posts.pop(), posts.pop()]
        assert {p[1]["role_model"]["role"] for p in saved_batch} == {"orchestrator", "worker"}
        assert all(p[1]["run_id"] == "zephyr" for p in saved_batch)
        expect(get("#pack-mascot")).to_contain_text("Pack active")
        for text in ("first", "second", "third"):
            page.fill("#main-input", text)
            page.click("#main-send-btn")
        get("#composer-queue-list li").nth(1).get_by_text("Remove").click()
        page.reload()
        expect(get("#composer-queue-list li")).to_have_count(2)
        assert not posts
        send_now = get("#composer-queue-list li").last.get_by_text("Send now")
        send_now.click()
        expect(get("#composer-queue-list li").first).to_contain_text("third")
        assert posts.pop()[0].endswith("/zephyr/cancel")
        for remaining in (1, 0):
            runs[1]["status"] = "completed"
            page.click("#refresh-btn")
            expect(get("#composer-queue-list li:visible")).to_have_count(remaining)
        assert [p["prompt"] for _, p in posts] == ["third", "first"]
        assert posts[0][1]["message_id"] != posts[1][1]["message_id"]
        page.fill("#main-input", "unsent")
        page.click('[data-run-id="vega"]')
        page.reload()
        expect(get(".run-title")).to_have_text("Vega")
        page.click('[data-run-id="zephyr"]')
        original_prompt = runs[1]["prompt"]
        runs[1]["prompt"] = "long prompt " * 100
        page.reload()
        more = get("#timeline .more-btn").first
        more.click()
        for status in ("completed", "running", "completed"):
            runs[1]["status"] = status
            page.click("#refresh-btn")
            expect(get("#run-header")).to_contain_text(status, ignore_case=True)
            expect(more).to_have_text("Show less")
        more.click()
        expect(more).to_have_text("Show more")
        page.click("#theme-btn")
        for width in (1024, 768, 390, 320):
            page.set_viewport_size({"width": width, "height": 775})
            page.reload()
            expect(get(".run-title")).to_have_text("Zephyr")
            for selector in ("#main-input", "#main-send-btn", "#tab-checks"):
                get(selector).click(trial=True)
            page.click("#toggle-right-btn")
            expect(get("#spawn-subagent-btn")).to_be_in_viewport()
            page.click("#toggle-right-btn")
        runs[1]["prompt"] = original_prompt
        # A cancellation before the first agent event leaves the follow-up at seq 0.
        page.set_viewport_size({"width": 1440, "height": 900})
        events[:] = [dict(seq=0, role="user", event=dict(type="text_delta", text="devam"),
                         created_at_ms=NOW)]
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

        # Memory Inspector: source link, edit, and delete
        page.click("#tab-memory")
        expect(get("#memory-list")).to_contain_text("Source: Zephyr")
        page.click('[data-memory-edit="1"]')
        page.fill("#edit-mem-title", "Updated reconnect rule")
        page.click("#edit-mem-save-btn")
        expect(get("#memory-list")).to_contain_text("Updated reconnect rule")
        page.click('[data-memory-delete="1"]')
        page.click("#confirm-mem-delete-btn")
        expect(get("#memory-list")).to_contain_text("No memories found")

        # Skill Recommendation: task-based recommendations with reasons
        page.click("#tab-skills")
        page.fill("#skill-recommend-input", "write unit tests with tdd")
        page.click("#skill-recommend-btn")
        expect(get("#skill-recommend-results")).to_contain_text("Name matches: tdd")

        # Proactive Maintenance: scheduled checks & run action + Retrospective
        page.click("#tab-checks")
        expect(get("#maintenance-card")).to_contain_text("Cargo tests")
        page.click('[data-maint-run="cargo-test"]')
        expect(get("#maintenance-card")).to_contain_text("passed")
        expect(get("#retrospective-card")).to_contain_text("Retry storm during reconnect")
        expect(get("#retrospective-card")).to_contain_text("read retried twice on src/server.rs")
        expect(get("#retrospective-card")).to_contain_text("Queue deduplicated by message_id.")
        expect(get("#retrospective-card")).to_contain_text("Keep message_id idempotent across daemon restarts.")
        page.click("#retrospective-save-btn")
        expect(get("#retrospective-card")).to_contain_text("Saved to Memory")
        assert retrospective_saved

        # Diff Review: summary, hunk & file approve/reject persistence
        page.click("#tab-diff")
        expect(get("#diff-review-summary")).to_contain_text("2 pending")
        first_hunk = get('.diff-hunk[data-hunk-id="0:0"]')
        first_hunk.get_by_role("button", name="Approve").click()
        expect(get("#diff-review-summary")).to_contain_text("1 approved")
        expect(get("#diff-review-summary")).to_contain_text("1 pending")
        expect(first_hunk).to_have_class(re.compile(r"is-approved"))
        # Switch away and back to verify persistence from /diff-review API
        page.click("#tab-chat")
        page.click("#tab-diff")
        expect(get("#diff-review-summary")).to_contain_text("1 approved")
        second_file_head = get('.diff-file[data-path="docs/web-ui.md"] .diff-file-head')
        second_file_head.get_by_role("button", name="Reject").click()
        expect(get("#diff-review-summary")).to_contain_text("1 rejected")
        second_file_head.get_by_role("button", name="Approve").click()
        expect(get("#diff-review-summary")).to_contain_text("Ready to merge")

        # Costs & Agent Performance tab + keyboard navigation
        page.click("#tab-skills")
        page.locator("#tab-skills").focus()
        page.keyboard.press("ArrowRight")
        expect(get("#tab-costs")).to_have_attribute("aria-selected", "true")
        expect(get("#pane-costs")).to_contain_text("$1.42")
        expect(get("#pane-costs")).to_contain_text("By Model")
        expect(get("#pane-costs")).to_contain_text("By Worker")
        expect(get("#pane-costs")).to_contain_text("Top Runs")
        page.click("#costs-scope-all")
        expect(get("#pane-costs")).to_contain_text("$3.85")
        page.click("#costs-subtab-performance")
        expect(get("#pane-costs")).to_contain_text("bugfix")
        expect(get("#pane-costs")).to_contain_text("codex / gpt-6.3-astra")
        expect(get("#pane-costs")).to_contain_text("80%")
        page.click("#costs-scope-project")
        expect(get("#pane-costs")).to_contain_text("100%")
        page.click("#tab-chat")
        # Identical prompts can be deliberate, separate turns.
        events[0]["event"]["text"] = runs[1]["prompt"]
        page.reload()
        expect(messages).to_have_text([runs[1]["prompt"], runs[1]["prompt"]])
        # A stale daemon with active runs explains why Reload cannot restart it yet.
        status_state.update(daemon_stale=True, active_runs=3, update_available=True)
        page.click("#refresh-btn")
        reload_btn = get("#reload-build-btn")
        expect(reload_btn).to_be_visible()
        expect(reload_btn).to_have_attribute("title", re.compile(r"3 active run"))
        reload_btn.click()
        expect(get("#toast-host")).to_contain_text("daemon will restart once 3 active run(s) finish")
        posts.pop()
        status_state.update(daemon_stale=False, active_runs=0, update_available=False)
        runs.clear()
        page.reload()
        expect(get("#welcome-view")).to_be_visible()
        page.click("#welcome-new-session")
        expect(get("#modal-box textarea")).to_be_visible()
        assert not errors, errors
        browser.close()


if __name__ == "__main__":
    test_workspace()
