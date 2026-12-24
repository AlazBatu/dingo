#!/usr/bin/env python3
"""Take the pictures of the README, the tour GIF and the website again from the current interface.

    python3 scripts/readme_pictures.py

Opens the real `index.html` with made-up data: every request is answered here, so no
session, project, name or path of yours can end up in a picture. Writes to
`assets/readme/` and `website/img/`. Needs Python Playwright with Chromium, Pillow, and
ffmpeg for the GIF.
"""

import os
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

# The routines of the stand-in are in local time and the browser below shows UTC.
os.environ["TZ"] = "UTC"
if hasattr(time, "tzset"):
    time.tzset()

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "assets/readme"
SITE = ROOT / "website/img"
sys.path.insert(0, str(ROOT / "crates/dingo-cli/tests"))
import workspace as ui  # noqa: E402  (the browser test's stand-in for the server)

PROJECT = "/work/acme-payments"
MEETINGS = "/work/Meetings"
TITLE = "Sprint Planning · Checkout API"
SCREEN = dict(width=1360, height=840)
GIF_SIZE = (1040, 680)
GIF_LIMIT = 3_000_000
GIF_HOLD = 2.7
GIF_FADE = (0.3, 3)  # seconds, steps


def at(day, hour, minute, second=0):
    return int(datetime(2026, 12, day, hour, minute, second, tzinfo=timezone.utc).timestamp() * 1000)


NOW = at(22, 21, 9)


# ---- Sessions ---------------------------------------------------------------


def run(run_id, name, prompt, status, role, worker, model, tokens, context_pct,
        parent=None, cost=0.2, project=PROJECT):
    row = ui.session("X", prompt, status, parent)
    row.update(
        id=run_id, name=name, role=role, worker=worker, project_root=project,
        branch=f"dingo/{run_id}", routing=dict(worker=worker, model=model, effort="high"),
        created_at_ms=NOW - 180_000, updated_at_ms=NOW, cost_usd=cost,
        tokens={"in": tokens * 88 // 100, "out": tokens - tokens * 88 // 100},
        context=dict(used=context_pct * 2000, window=200_000),
    )
    return row


RUNS = [
    run("run-alpha-1", "Webhook Retry & Idempotency",
        "Add retry backoff with jitter and idempotency keys to our webhooks.",
        "running", "alpha", "claude", "claude-sonnet-5-6", 32500, 32, cost=0.38),
    run("run-hunter-1", "Retry Backoff Engine",
        "Add bounded exponential backoff + jitter to the webhook dispatcher",
        "running", "hunter", "codex", "gpt-6.3-astra", 22400, 70, "run-alpha-1"),
    run("run-scout-1", "Idempotency Race Audit",
        "Audit SQLite uniqueness constraints for concurrent replays",
        "running", "scout", "claude", "claude-sonnet-5-6", 16800, 52, "run-alpha-1"),
    run("run-watchdog-1", "Integration Test Gate",
        "Add retry storm + dead-letter tests and gate the merge",
        "ready_for_merge", "watchdog", "codex", "gpt-6.3-astra", 13800, 43, "run-alpha-1"),
    run("run-audit-2", "Rate-Limit Guard", "Add token-bucket guard on /v1/webhooks",
        "completed", "hunter", "opencode", "kimi-k2", 10800, 33, "run-alpha-1"),
    run("sprint-summary", "Sprint Planning Summary",
        # The shape "Summarize" sends: the quoted note, its source, then the request.
        "> [00:08] Alex: Let's lock the webhook retry policy before Friday's beta cut.\n"
        "> [00:58] Note: Decision: ship the beta once retry tests and rate-limit guards pass.\n"
        f"Meeting: {TITLE}\n\n"
        "Summarize this meeting with key decisions and an Owner / Task / Deadline table.",
        "completed", "alpha", "claude", "claude-sonnet-5-6", 9600, 8, cost=0.09, project=MEETINGS),
]


def events(*items):
    return [
        dict(seq=i, role="alpha", event=item, created_at_ms=NOW - (len(items) - i) * 2000)
        for i, item in enumerate(items, 1)
    ]


STARTED = dict(type="started", cli="claude", model="claude-sonnet-5-6")
EVENTS = {
    "run-alpha-1": events(
        STARTED,
        dict(type="tool_call", name="read", input=dict(path="src/webhooks/dispatch.rs")),
        dict(type="tool_result", name="read", output="read"),
        dict(type="text_delta", text="""\
I split this into parallel git worktrees:

- **Hunter** is adding bounded backoff with full jitter (`250ms` → `30s`, max 6 attempts).
- **Scout** is checking duplicate delivery races on `idempotency_key`.
- **Watchdog** finished the integration suite: **42 passed, 0 failed**."""),
    ),
    "sprint-summary": events(
        STARTED,
        dict(type="text_delta", text="""\
### Key Decisions

- **Webhook retries:** Lock backoff with jitter + idempotency keys before the beta.
- **Cross-platform CI gate:** `cargo test --workspace` must pass on macOS, Linux and Windows.
- **On-device voice:** Keep speech language packs opt-in so core installs stay lightweight.

### Action Items

| Owner | Task | Deadline |
|---|---|---|
| **Alex** | Review retry engine diff in Dingo Merge Queue | Thu 17:00 |
| **You (via Alpha)** | Split backoff + idempotency worktrees and verify tests | Thu 14:00 |
| **Sam** | Confirm Windows & Linux CI suites stay green | Fri 12:00 |

Want me to dispatch **Hunter** to start the retry worktree right now?"""),
    ),
}

BOT_LINES = dict(
    alpha="Coordinates the pack, delegates work and keeps every branch moving.",
    hunter="Ships focused implementation slices in isolated worktrees with clean checks.",
    scout="Maps architecture, compares trade-offs and finds the risky parts first.",
    watchdog="Reviews diffs for regressions, missing tests and unsafe changes.",
)


# ---- Rooms ------------------------------------------------------------------


def says(sender, body, minute, second, **extra):
    return dict(sender=sender, body=body, at=at(22, 21, minute, second), **extra)


def room(room_id, name, members, messages=()):
    return dict(
        id=room_id, name=name, project=PROJECT, status="agreed", turn=4, revision=1,
        members={m: m.title() for m in members}, participants=members, approvals=members,
        queue=[], objections={}, proposal="SQLite", notes=["Handshake · SQLite"],
        messages=list(messages),
    )


ROOMS = [
    room("api", "API Architecture", ["alpha", "hunter", "scout", "watchdog"], [
        says(None, "@hunter @scout Should webhook idempotency keys live in SQLite or Redis for "
             "local-first deployments?", 7, 13),
        says("scout", "Keep them in SQLite with a UNIQUE(endpoint_id, idempotency_key) index under "
             "WAL mode. Zero external infra, survives restarts, and sub-millisecond lookups up to "
             "5M rows.", 7, 43),
        says("hunter", "Agreed with @scout. I will add a background 24h prune sweep in "
             "src/webhooks/store.rs and cover concurrent replays with a multi-thread test.",
             8, 23, action="approve"),
        says("watchdog", "Approved once the replay test verifies duplicate delivery under crash "
             "recovery.", 8, 53, action="approve"),
        says("alpha", "Consensus reached. @hunter go ahead in a fresh worktree; @watchdog will "
             "review the diff once cargo test exits 0.", 9, 23, action="approve"),
    ]),
    room("beta", "Beta Release Prep", ["alpha", "watchdog"]),
]


# ---- Meetings and voice -----------------------------------------------------


def line(timestamp, channel, text):
    return dict(timestamp=timestamp, channel=channel, text=text)


def saved(name, title, when):
    return dict(name=name, title=title, path=f"{MEETINGS}/{name}", modified=when / 1000, size=120)


RECORDING = dict(
    id="m1", title=TITLE, elapsed_secs=258, mic_level=74, sys_level=48, silent_secs=0,
    partial_system="Perfect, I'll check the merge queue as soon as the CI gate turns green…",
    entries=[
        line("00:08", "Speaker 1", "Let's lock the retry policy for webhook deliveries before "
             "Friday's beta cut."),
        line("00:24", "Mic", "Agreed. I'll have Alpha split the worktree into two parallel tasks: "
             "exponential backoff and idempotency keys."),
        line("00:41", "Speaker 2", "Make sure cargo test --workspace stays green on Linux and "
             "Windows before merging."),
        line("00:58", "Note", "Decision: ship the beta once retry tests and rate-limit guards pass."),
        line("01:12", "Mic", "Noted. Let's summarize action items and assign Watchdog to review "
             "the diff right after this call."),
    ],
)
meeting_state = dict(
    available=True, supported=True, missing=[], output_dir=MEETINGS, lang="en", bot_id=None,
    installed_languages=[dict(code="en", label="English")], last_file=None, last_error=None,
    active=None,
    recent_files=[
        saved("sprint.md", TITLE, NOW),
        saved("sync.md", "Architecture Sync · On-Device Voice", at(21, 21, 11)),
    ],
)


def pack(pack_id, name, category, description, languages, size):
    return dict(
        id=pack_id, name=name, category=category, kind="", description=description,
        languages=languages, license="", size=size, version=1, schema_version=1,
        installed_version=None, default_suggested=False, status="not_installed", error=None,
    )


# Names and sizes as in crates/dingo-cli/src/web/voice_packs.rs.
VOICE = dict(
    default_language="en", system_language="en", models_dir="/work/models", total_stt_packs=38,
    dictation_available=True, meetings_supported=True, custom_words=[],
    packs=[
        pack("tinyasr-en", "English · Spanish · Italian · Portuguese", "stt", "",
             ["en", "es", "it", "pt"], "32 MB"),
        pack("speaker-id", "Identify different speakers", "feature",
             "Label each remote speaker separately in meeting notes (Speaker 1, Speaker 2…).",
             [], "25 MB"),
        pack("supertonic-3", "Read replies aloud", "feature",
             "Listen to assistant replies with local voices on this computer.", ["en"], "385 MB"),
    ],
)


# ---- Notes, files and routines ----------------------------------------------


def note(number, title, body, writer, name, minutes, pinned=False):
    then = NOW - minutes * 60_000
    return dict(
        id=number, project_root=PROJECT, run_id=writer, kind="decision", title=title, body=body,
        tags=[], files=[], pinned=pinned, created_at_ms=then, updated_at_ms=then,
        source_run=dict(id=writer, name=name, role="hunter", status="completed", prompt_preview=""))


NOTES = [
    note(1, "Keep idempotency keys in SQLite", "One UNIQUE index on (endpoint_id, idempotency_key). "
         "No Redis: the app has to run without extra services.",
         "run-scout-1", "Idempotency Race Audit", 9, pinned=True),
    note(2, "Retry webhooks with full jitter", "Start at 250 ms, cap at 30 s, stop after 6 attempts. "
         "Fixed delays caused a retry storm in staging.", "run-hunter-1", "Retry Backoff Engine", 22),
    note(3, "Run the replay test after a crash fix", "cargo test replay takes 4 seconds and catches "
         "duplicate deliveries that the unit tests miss.", "run-watchdog-1", "Integration Test Gate", 180),
    note(4, "Never log the signing secret", "Webhook headers go through redact() before they reach "
         "the log.", "run-audit-2", "Rate-Limit Guard", 1500),
]

SHEET_FILE = f"{PROJECT}/reports/retry-timing.xlsx"
FILES = []  # filled after the first picture, which has no room for them
REPORT = [dict(path=SHEET_FILE, shown="reports/retry-timing.xlsx", made=True, modified_ms=NOW,
              size=9120, kind="sheet")]


def sheet():
    def head(text):
        return dict(t=text, b=True, bg="#c9e4de")

    def number(text, color=None):
        return dict(t=text, n=True, **({"bg": color} if color else {}))

    good, slow = "#cdeac0", "#ffd6a5"
    rows = [[head(t) for t in ("Endpoint", "Attempts", "Median wait", "Longest wait", "Delivered")]]
    for name, tries, median, longest, share, color in [
        ("orders.created", "1,204", "0.4 s", "3.9 s", "100%", good),
        ("orders.refunded", "311", "0.5 s", "7.2 s", "100%", good),
        ("payouts.settled", "894", "1.1 s", "28.6 s", "98.2%", slow),
        ("disputes.opened", "57", "0.4 s", "2.1 s", "100%", good),
        ("customers.updated", "2,480", "0.3 s", "4.4 s", "99.9%", good),
    ]:
        rows.append([dict(t=name), number(tries), number(median), number(longest), number(share, color)])
    return dict(path=SHEET_FILE, version="v1", kind="sheet", parts=["By endpoint", "By hour"], part=0,
                height=len(rows), width=5, shown_width=5, merged=[], rows=rows, **{"from": 0})


ROUTINES = ui.routine_data()
for item in ROUTINES["routines"]:
    item["project"] = item["project"] and PROJECT
for item in ROUTINES["runs"]:
    item["error"] = item["error"] and "Verification failed"


def respond(route):
    url = route.request.url
    path = url.split("?")[0]
    if path.endswith("/api/memory"):
        return route.fulfill(json=dict(project_root=PROJECT, headline_limit=12, memories=NOTES))
    if path.endswith("/api/routines"):
        return route.fulfill(json=ROUTINES)
    if path.endswith("/run-alpha-1/files"):
        return route.fulfill(json=dict(files=FILES, more=0))
    if path.endswith("/run-alpha-1/file"):
        return route.fulfill(json=sheet())
    if path.endswith("/api/meetings"):
        return route.fulfill(json=meeting_state)
    if path.endswith("/api/voice-packs"):
        return route.fulfill(json=VOICE)
    if path.endswith("/api/dictation"):
        return route.fulfill(json=dict(available=True, ready=True, languages=["en"]))
    if path.endswith("/api/rooms"):
        chosen = next((r for r in ROOMS if f"id={r['id']}" in url), None)
        return route.fulfill(json=dict(rooms=ROOMS, room=chosen))
    if path.endswith("/events"):
        after = int(url.split("after=")[1].split("&")[0]) if "after=" in url else 0
        found = next((v for k, v in EVENTS.items() if f"/{k}/" in path), [])
        return route.fulfill(json=dict(
            events=[e for e in found if e["seq"] > after], truncated=False))
    if path.endswith("/quota"):
        window = dict(label="Weekly", used_pct=36, remaining_pct=64, reset_at="Dec 28")
        return route.fulfill(json=dict(fetched_at_ms=NOW, providers=[
            dict(provider="claude", windows=[window], models=[], summary=None, error=None)]))
    if path.endswith("/workflow"):
        return route.fulfill(json=dict(workflow=None))
    if path.endswith("/status"):
        return route.fulfill(json=dict(
            daemon_running=True, cwd=PROJECT, permission_mode="auto", git_hash="0000000",
            pending_approvals=[], **ui.status_state))
    return ui.respond(route)


# ---- Pictures ---------------------------------------------------------------


def site(name, shot, box=None, size=(1920, 1186)):
    """Save a picture of the README, or the part of it in `box` (in screen points), for the site."""
    picture = Image.open(OUT / f"{shot}.png").convert("RGB")
    if box:
        picture = picture.crop([2 * edge for edge in box])
    height = round(picture.height * size[0] / picture.width)
    if abs(height - size[1]) > 2:
        sys.exit(f"{name}: {size[0]} x {height}, but the page expects {size[0]} x {size[1]}")
    picture.resize(size, Image.LANCZOS).save(SITE / f"{name}.webp", quality=88, method=6)
    print(f"  website/img/{name}.webp")


def take_pictures(browser):
    ui.runs[:] = RUNS
    ui.machine_load.update(cpu=34, ram=52, runs=[])
    for bot in ui.bots_state:
        bot["profile"]["instructions"] = BOT_LINES[bot["bot_id"]]

    page = browser.new_page(
        viewport=SCREEN, device_scale_factor=2, color_scheme="dark",
        locale="en-US", timezone_id="UTC")
    page.set_default_timeout(8000)
    errors = []
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.clock.install(time=NOW / 1000 + 4)
    page.route("**/*", respond)
    page.goto(ui.PRIVATE_LINK)
    page.wait_for_selector(".run-title")

    def shoot(name, whole_chat=True):
        page.mouse.move(SCREEN["width"] - 2, SCREEN["height"] // 2)
        page.wait_for_timeout(1500)
        hidden = page.locator("#chat-scroll").evaluate("p => p.scrollHeight - p.clientHeight")
        if whole_chat and hidden > 0:
            sys.exit(f"{name}: the chat is {hidden}px too long for one screen, shorten its text")
        page.screenshot(path=OUT / f"{name}.png")
        print(f"  {name}.png")

    def open_run(run_id):
        page.locator(f'#run-list .run-row[data-run-id="{run_id}"]').first.click()
        page.click("#tab-chat")

    open_run("run-alpha-1")
    shoot("01-chat")
    page.click("#tab-map")
    shoot("02-pack-graph")
    page.click("#tab-chat")
    FILES.extend(REPORT)
    page.click("#toggle-right-btn")
    page.click("#panel-tab-files")
    page.locator("#files-view").get_by_text("retry-timing.xlsx").first.click()
    shoot("08-files", whole_chat=False)
    page.click("#close-right-btn")
    FILES.clear()
    page.click("#sb-mode-bots")
    page.locator("#sidebar, body").first.get_by_text("Hunter", exact=True).first.click()
    shoot("03-bots")
    page.click("#sb-mode-rooms")
    page.get_by_text("API Architecture", exact=True).first.click()
    shoot("04-rooms")
    page.click("#sb-mode-projects")
    open_run("sprint-summary")
    shoot("06-meeting-chat")
    meeting_state["active"] = RECORDING
    open_run("run-alpha-1")
    page.get_by_text("Meetings", exact=True).first.click()
    shoot("05-meetings-live")
    meeting_state["active"] = None
    page.click("#tab-memory")
    shoot("memory")
    # The site is read on phones too, where a whole window would be too small to read.
    page.set_viewport_size(dict(width=500, height=596))
    shoot("memory-m")
    page.set_viewport_size(SCREEN)
    page.clock.set_fixed_time(ui.ROUTINE_NOW)
    page.click("#tab-routines")
    shoot("07-routines")
    page.clock.set_fixed_time(NOW / 1000 + 4)
    ui.open_settings(page)
    page.locator(".settings-nav-btn", has_text="Voice").first.click()
    shoot("voice-packs")
    page.close()
    site("map", "02-pack-graph")
    site("map-m", "02-pack-graph", (574, 133, 1069, 690), (1000, 1125))
    site("meetings", "05-meetings-live")
    site("meetings-m", "05-meetings-live", (572, 128, 1332, 657), (1000, 696))
    site("memory", "memory")
    site("memory-m", "memory-m", size=(1000, 1191))
    site("rooms", "04-rooms", (276, 14, 1352, 790), (1200, 866))
    site("summary", "06-meeting-chat", (415, 78, 1205, 648), (1200, 866))
    site("routines", "07-routines", (276, 14, 1352, 790), (1200, 866))
    site("files", "08-files", (276, 14, 1352, 790), (1200, 866))
    for name in ("memory", "memory-m"):  # only the site shows them
        (OUT / f"{name}.png").unlink()
    if errors:
        sys.exit(f"The interface reported errors: {errors}")


# ---- Tour GIF ---------------------------------------------------------------

TOUR = [
    ("01-chat", "Chat & Parallel Tasks", "Lead agent delegates work across isolated git worktrees"),
    ("02-pack-graph", "Live Pack Graph", "Alpha + Hunter, Scout & Watchdog running in parallel branches"),
    ("03-bots", "Bots & Personas", "Dedicated bot identities with scoped memory and routing"),
    ("04-rooms", "Rooms", "Multi-bot group chat with @mention routing & voice dictation"),
    ("05-meetings-live", "Live Meeting Assistant", "Dual-channel on-device transcription with speaker labels"),
    ("06-meeting-chat", "Meeting → Summary Chat", "One-click isolated chat with decisions & action items"),
]

# Colors and font come from the interface itself, so a new theme reaches the GIF too.
CAPTION = """
([dir, shot, step, steps, title, text]) => {
  const css = getComputedStyle(document.documentElement);
  const v = n => css.getPropertyValue(n).trim();
  const font = getComputedStyle(document.body).fontFamily;
  document.body.replaceChildren();
  document.body.style.cssText = `margin:0;display:block;overflow:hidden;background:${v('--bg')};font-family:${font}`;
  const make = (parent, tag, style, words) => {
    const node = document.createElement(tag);
    node.style.cssText = style;
    if (words) node.textContent = words;
    return parent.appendChild(node);
  };
  const picture = make(document.body, 'img', 'display:block;width:1040px;height:642px');
  const bar = make(document.body, 'div', `box-sizing:border-box;height:38px;padding:0 16px;display:flex;align-items:center;gap:10px;border-top:1px solid ${v('--line')};font-size:14px;color:${v('--text')}`);
  make(bar, 'b', 'font-weight:600', `${step + 1}. ${title}`);
  make(bar, 'span', `color:${v('--muted')}`, text);
  const dots = make(bar, 'span', 'margin-left:auto;display:flex;gap:6px');
  for (let i = 0; i < steps; i++)
    make(dots, 'i', `height:6px;border-radius:3px;width:${i === step ? 18 : 6}px;background:${v(i === step ? '--accent' : '--faint')}`);
  picture.src = shot;
  return picture.decode();
}
"""


def make_gif(browser):
    width, height = GIF_SIZE
    target = OUT / "dingo-tour.gif"
    with tempfile.TemporaryDirectory() as folder:
        folder = Path(folder)
        page = browser.new_page(viewport=dict(width=width, height=height), color_scheme="dark")

        def serve(route):
            name = route.request.url.rsplit("/", 1)[-1]
            if name.startswith("tour-"):
                return route.fulfill(path=OUT / name.removeprefix("tour-"))
            return respond(route)

        page.route("**/*", serve)
        frames = []
        for step, (name, title, text) in enumerate(TOUR):
            page.goto("about:blank")
            page.goto(ui.PRIVATE_LINK)
            page.wait_for_selector(".run-title")
            page.evaluate(CAPTION, [None, f"/tour-{name}.png", step, len(TOUR), title, text])
            frames.append(folder / f"{step}.png")
            page.screenshot(path=frames[-1])
        page.close()

        # Hold each screen, then fade to the next one; the last fades back to the first.
        seconds, steps = GIF_FADE
        inputs, chain, order = [], [], []
        for frame in frames:
            inputs += ["-i", str(frame)]
        for i in range(len(frames)):
            following = (i + 1) % len(frames)
            uses = 2 * steps + 1
            chain.append(f"[{i}]format=rgb24,split={uses}" + "".join(f"[s{i}_{k}]" for k in range(uses)))
            order.append((f"[s{i}_0]null", GIF_HOLD))
            for k in range(1, steps + 1):
                mix = k / (steps + 1)
                order.append((f"[s{i}_{k}][s{following}_{steps + k}]blend=all_expr='A*{1 - mix}+B*{mix}'",
                              seconds / steps))
        stills = []
        for n, (source, _) in enumerate(order):
            chain.append(f"{source}[o{n}]")
            stills += ["-map", f"[o{n}]", "-frames:v", "1", "-update", "1", str(folder / f"f{n:03}.png")]
        ffmpeg("-filter_complex", ";".join(chain), *stills, before=inputs)
        script = folder / "frames.txt"
        listed = [f"file 'f{n:03}.png'\nduration {hold}" for n, (_, hold) in enumerate(order)]
        script.write_text("\n".join(listed + [f"file 'f{len(order) - 1:03}.png'"]))
        ffmpeg("-filter_complex",
               "split[a][b];[a]palettegen=stats_mode=single[p];[b][p]paletteuse=new=1:dither=none",
               "-fps_mode", "vfr", "-loop", "0", str(target),
               before=["-f", "concat", "-safe", "0", "-i", str(script)])
    size = target.stat().st_size
    print(f"  {target.name} ({size / 1e6:.2f} MB)")
    if size > GIF_LIMIT:
        sys.exit(f"{target.name} is over {GIF_LIMIT / 1e6:.0f} MB")


def ffmpeg(*args, before):
    subprocess.run(["ffmpeg", "-v", "error", "-y", *before, *args], check=True)


if __name__ == "__main__":
    with sync_playwright() as playwright:
        chromium = playwright.chromium.launch()
        print("Writing to assets/readme/")
        take_pictures(chromium)
        make_gif(chromium)
        chromium.close()
