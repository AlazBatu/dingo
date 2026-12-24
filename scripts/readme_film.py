#!/usr/bin/env python3
"""Record the film at the top of the README: Dingo while somebody uses it.

    python3 scripts/readme_film.py

Opens the real `index.html`, moves a pointer, types and clicks. The answers come from this
script and `readme_pictures.py`, so nothing of yours can end up in the film. Agents that need
minutes are done in seconds. Writes `assets/readme/dingo-tour.gif`. Needs Python Playwright
with Chromium, and ffmpeg.
"""

import base64
import subprocess
import sys
import tempfile
import time
from datetime import timezone
from pathlib import Path

from playwright.sync_api import sync_playwright

import readme_pictures as demo

ui = demo.ui
SCREEN = dict(width=1280, height=790)
WIDTH, FPS, LIMIT = 1100, 12, 9_500_000
PROMPT = "Add retry backoff with jitter and idempotency keys to our webhooks."
START = ui.ROUTINE_NOW.replace(tzinfo=timezone.utc).timestamp()
opened = time.time()
sent = None  # when the message went out
meeting_at = 0


def now():
    return int((START + time.time() - opened) * 1000)


def since_sent():
    return time.time() - sent if sent else -1


# When each agent starts and ends, in seconds after the message, and how it ends.
AGENTS = {
    "run-hunter-1": (3.0, 19, "ready_for_merge"),
    "run-scout-1": (3.8, 11.5, "completed"),
    "run-watchdog-1": (4.6, 21, "completed"),
    "run-audit-2": (5.4, 13.5, "completed"),
}
SAYS = """\
I split this into parallel git worktrees:

- **Hunter** is adding bounded backoff with full jitter (`250ms` → `30s`, max 6 attempts).
- **Scout** is checking duplicate delivery races on `idempotency_key`.
- **Watchdog** runs the integration suite against both branches.

The timing of every endpoint is in `reports/retry-timing.xlsx`."""


def runs():
    t, found = since_sent(), []
    for run in demo.RUNS:
        run = dict(run)
        if run["id"] == "sprint-summary":
            run.update(project_root=demo.PROJECT, created_at_ms=now() - 7_200_000, updated_at_ms=now() - 7_000_000)
        elif t < 0:
            continue
        else:
            begin, end, result = AGENTS.get(run["id"], (0, 999, ""))
            if t < begin:
                continue
            part = min(1, (t - begin + 1) / (min(end, 24) - begin + 1))
            run.update(
                created_at_ms=int(now() - (t - begin) * 1000), updated_at_ms=now(),
                status="running" if t < end else result,
                tokens={k: int(v * part) for k, v in run["tokens"].items()},
                context=dict(run["context"], used=int(run["context"]["used"] * part)),
                cost_usd=run["cost_usd"] * part)
        found.append(run)
    return found


def events():
    t = since_sent()
    script = [(0.2, demo.STARTED),
              (0.6, dict(type="tool_call", name="read", input=dict(path="src/webhooks/dispatch.rs"))),
              (1.8, dict(type="tool_result", name="read", output="read"))]
    words = SAYS.split(" ")
    script += [(6.2 + i * 0.075, dict(type="text_delta", text=word + " ")) for i, word in enumerate(words)]
    return [dict(seq=i, role="alpha", event=event, created_at_ms=int(now() - (t - at) * 1000))
            for i, (at, event) in enumerate(script, 1) if at <= t]


def respond(route):
    global sent
    request, path = route.request, route.request.url.split("?")[0]
    if path.endswith("/api/runs"):
        if request.method == "POST":
            sent = time.time()
            return route.fulfill(json=dict(ok=True, run_id="run-alpha-1"))
        return route.fulfill(json=dict(runs=runs()))
    if path.endswith("/run-alpha-1/events"):
        after = int(request.url.split("after=")[1].split("&")[0]) if "after=" in request.url else 0
        return route.fulfill(json=dict(events=[e for e in events() if e["seq"] > after], truncated=False))
    if path.endswith("/run-alpha-1/files"):
        return route.fulfill(json=dict(files=demo.REPORT if since_sent() > 9 else [], more=0))
    if path.endswith("/api/meetings") and demo.meeting_state["active"]:
        running = time.time() - meeting_at
        shown = demo.RECORDING["entries"][:1 + int(running / 1.1)]
        mic, system = (35 + int(running * step) % 50 for step in (30, 50))
        state = dict(demo.meeting_state, active=dict(
            demo.RECORDING, elapsed_secs=int(252 + running), mic_level=mic, sys_level=system, entries=shown))
        return route.fulfill(json=state)
    return demo.respond(route)


POINTER = """
() => {
  const NS = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(NS, 'svg'), arrow = document.createElementNS(NS, 'path');
  svg.setAttribute('viewBox', '0 0 24 24');
  arrow.setAttribute('d', 'M4 2l15 11.2-6.6 1L16 21.6l-3.1 1.4-3.5-7.3L4 20z');
  arrow.setAttribute('fill', '#111'); arrow.setAttribute('stroke', '#fff'); arrow.setAttribute('stroke-width', '1.6');
  svg.append(arrow);
  svg.style.cssText = 'position:fixed;z-index:99999;width:26px;height:26px;pointer-events:none;filter:drop-shadow(0 2px 3px rgb(0 0 0/.5));left:-40px;top:-40px';
  document.documentElement.append(svg);
  addEventListener('mousemove', e => { svg.style.left = e.clientX - 4 + 'px'; svg.style.top = e.clientY - 2 + 'px'; }, true);
  addEventListener('mousedown', e => {
    const ring = document.createElement('i');
    ring.style.cssText = `position:fixed;z-index:99998;left:${e.clientX - 18}px;top:${e.clientY - 18}px;width:36px;height:36px;border-radius:50%;background:rgb(69 198 178/.45);pointer-events:none`;
    document.documentElement.append(ring);
    ring.animate([{ scale: .2, opacity: 1 }, { scale: 1.3, opacity: 0 }], { duration: 450, easing: 'ease-out' }).onfinish = () => ring.remove();
  }, true);
}
"""


class Hand:
    """Moves like a person: slower at both ends, and never jumps."""

    def __init__(self, page):
        self.page, self.at = page, (640, 560)
        page.mouse.move(*self.at)

    def to(self, target, seconds=0.65):
        box = target.bounding_box()
        end = (box["x"] + min(box["width"] / 2, 120), box["y"] + box["height"] / 2)
        begin, started = self.at, time.time()
        while True:
            part = min(1, (time.time() - started) / seconds)
            eased = part * part * (3 - 2 * part)
            self.page.mouse.move(*(a + (b - a) * eased for a, b in zip(begin, end)))
            if part == 1:
                break
            self.page.wait_for_timeout(16)
        self.at = end

    def click(self, target, seconds=0.65):
        self.to(target, seconds)
        self.page.wait_for_timeout(120)
        self.page.mouse.down()
        self.page.wait_for_timeout(60)
        self.page.mouse.up()


def play(page):
    global meeting_at
    get, wait, hand = page.locator, page.wait_for_timeout, Hand(page)
    wait(900)
    hand.click(get("#main-input"))
    page.keyboard.type(PROMPT, delay=26)
    wait(250)
    hand.click(get("#main-send-btn"), 0.5)
    page.wait_for_selector(".run-title")
    wait(8800)
    hand.click(get("#tab-map"))
    wait(4300)
    hand.click(get("#tab-chat"))
    wait(500)
    hand.click(get("#run-files").get_by_role("button", name="retry-timing.xlsx"))
    wait(1300)
    hand.click(get("#files-view .sheet td").filter(has_text="28.6 s"))
    wait(200)
    page.keyboard.type("Why is this one so slow?", delay=32)
    page.keyboard.press("Enter")
    wait(1700)
    hand.click(get("#close-right-btn"))
    hand.click(get("#tab-routines"))
    wait(2900)
    demo.meeting_state["active"], meeting_at = demo.RECORDING, time.time()
    hand.click(get("#tab-meetings"))
    wait(6200)


def film(browser, folder):
    demo.meeting_state["active"] = None
    ui.machine_load.update(cpu=34, ram=52, runs=[])
    html = ui.HTML.read_text(encoding="utf-8")
    assert html.count("var POLL_MS = 2000;") == 1
    page = browser.new_page(viewport=SCREEN, device_scale_factor=2, color_scheme="light", locale="en-US", timezone_id="UTC")
    page.add_init_script("localStorage.setItem('dingo.theme', 'light')")
    page.set_default_timeout(8000)
    errors, frames = [], []
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.clock.install(time=START + time.time() - opened)
    page.route("**/*", respond)
    # The agents above work in seconds, so the page looks for news more often too.
    page.route("http://localhost/", lambda route, _: route.fulfill(
        body=html.replace("var POLL_MS = 2000;", "var POLL_MS = 300;"), content_type="text/html"))
    page.goto(ui.PRIVATE_LINK)
    page.locator("#new-session-btn").click()
    page.evaluate(POINTER)
    page.wait_for_timeout(600)

    recorder = page.context.new_cdp_session(page)

    def keep(frame):
        name = folder / f"{len(frames):05}.jpg"
        name.write_bytes(base64.b64decode(frame["data"]))
        frames.append((frame["metadata"]["timestamp"], name))
        recorder.send("Page.screencastFrameAck", dict(sessionId=frame["sessionId"]))

    recorder.on("Page.screencastFrame", keep)
    recorder.send("Page.startScreencast", dict(format="jpeg", quality=95, maxWidth=2560, maxHeight=1580))
    play(page)
    recorder.send("Page.stopScreencast")
    page.close()
    if errors:
        sys.exit(f"The interface reported errors: {errors}")
    return frames


def main():
    with tempfile.TemporaryDirectory() as raw, sync_playwright() as playwright:
        folder = Path(raw)
        chromium = playwright.chromium.launch()
        frames = film(chromium, folder)
        chromium.close()
        ends = [t for t, _ in frames[1:]] + [frames[-1][0] + 1.2]
        listed = [f"file '{name.name}'\nduration {end - t:.4f}" for (t, name), end in zip(frames, ends)]
        (folder / "frames.txt").write_text("\n".join(listed + [f"file '{frames[-1][1].name}'"]))
        target = demo.OUT / "dingo-tour.gif"
        subprocess.run([
            "ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", str(folder / "frames.txt"),
            "-filter_complex",
            f"fps={FPS},scale={WIDTH}:-2:flags=lanczos,split[a][b];[a]palettegen=max_colors=256:stats_mode=full[p];"
            "[b][p]paletteuse=dither=none:diff_mode=rectangle",
            "-loop", "0", str(target)], check=True)
        size = target.stat().st_size
        print(f"{target.name}: {len(frames)} frames, {ends[-1] - frames[0][0]:.0f} s, {size / 1e6:.1f} MB")
        if size > LIMIT:
            sys.exit(f"{target.name} is over {LIMIT / 1e6:.1f} MB, which GitHub does not show")


if __name__ == "__main__":
    main()
