#!/usr/bin/env python3
"""Record the film at the top of the README: Dingo while somebody uses it.

    python3 scripts/readme_film.py

Opens the real `index.html`, moves a pointer, types and clicks. The answers come from this
script and `readme_pictures.py`, so nothing of yours can end up in the film. Agents that need
minutes are done in seconds. The recording is cut into scenes: a card says what comes next, a
camera moves closer to what matters, and a line below names the scene. Writes
`assets/readme/dingo-tour.webp`. Needs Python Playwright with Chromium, Pillow and
numpy.
"""

import base64
import bisect
import io
import struct
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import timezone
from pathlib import Path

import numpy
from PIL import Image
from playwright.sync_api import sync_playwright

import readme_pictures as demo

ui = demo.ui
SCREEN = dict(width=1280, height=790)
VIEW = (1400, 864)  # the part of the film that shows the app
FILM = (1400, 936)  # with the line below it
FPS, LIMIT = 15, 9_900_000
STILL, MOVING = 82, 42  # quality of what stands still, and of what the camera passes
CARD, FADE, GLIDE = 1.9, 0.27, 0.95  # seconds
SCENES = [
    ("Ask once", "Say what you need. Alpha plans the work."),
    ("Agents work in parallel", "Each one gets its own task and its own copy of the project."),
    ("Watch them on the map", "See who is working, who is done and what it used."),
    ("Open what they made", "Mark a place in the file and say what you want."),
    ("Let bots work on a schedule", "Every night, on weekdays or once. The calendar shows how it went."),
    ("Turn meetings into notes", "Speech becomes text on your own computer."),
]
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
    "run-hunter-1": (4.0, 44, "ready_for_merge"),
    "run-scout-1": (5.4, 27, "completed"),
    "run-watchdog-1": (6.8, 47, "completed"),
    "run-audit-2": (8.2, 30, "completed"),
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
            part = min(1, (t - begin + 1) / (min(end, 45) - begin + 1))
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
              (2.8, dict(type="tool_result", name="read", output="read"))]
    words = SAYS.split(" ")
    script += [(10.0 + i * 0.13, dict(type="text_delta", text=word + " ")) for i, word in enumerate(words)]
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
        return route.fulfill(json=dict(files=demo.REPORT if since_sent() > 16 else [], more=0))
    if path.endswith("/api/meetings") and demo.meeting_state["active"]:
        running = time.time() - meeting_at
        shown = demo.RECORDING["entries"][:1 + int(running / 2)]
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


class Director:
    """Moves the pointer like a person and remembers where the camera looks and where to cut."""

    def __init__(self, page):
        self.page, self.at = page, (640, 560)
        self.camera = []  # for each scene: (time, center x, center y, zoom), in screen points
        self.cuts = []  # (time a scene begins, time it ends)
        page.mouse.move(*self.at)

    def scene(self, zoom=1.0, at=(640, 395)):
        """Everything since the last `cut` is left out. The camera starts here without moving."""
        self.cuts.append([time.time(), None])
        self.camera.append([(time.time(), *at, zoom)])

    def cut(self):
        self.cuts[-1][1] = time.time()

    def look(self, target=None, zoom=1.0, shift=(0, 0)):
        x, y = 640, 395
        if target is not None:
            box = target.bounding_box()
            x, y = box["x"] + box["width"] / 2 + shift[0], box["y"] + box["height"] / 2 + shift[1]
        self.camera[-1].append((time.time(), x, y, zoom))

    def to(self, target, seconds=0.9):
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

    def click(self, target, seconds=0.9):
        self.to(target, seconds)
        self.page.wait_for_timeout(250)
        self.page.mouse.down()
        self.page.wait_for_timeout(70)
        self.page.mouse.up()


def play(page):
    global meeting_at
    get, wait, act = page.locator, page.wait_for_timeout, Director(page)
    act.scene()
    wait(1300)
    act.look(get("#main-input"), 1.6, (0, -70))
    act.click(get("#main-input"))
    wait(500)
    page.keyboard.type(PROMPT, delay=48)
    wait(1100)
    act.click(get("#main-send-btn"))
    wait(350)
    act.cut()

    page.wait_for_selector(".run-title")
    wait(900)
    act.scene()
    wait(1500)
    act.look(get("#timeline"), 1.6, (0, -30))
    wait(8200)
    act.look(get("#timeline .msg-body").last, 1.6, (0, 20))
    wait(6500)
    act.look()
    wait(1500)
    act.click(get("#tab-map"))
    wait(500)
    act.cut()

    act.scene()
    wait(1700)
    act.look(get("#map-canvas-wrap"), 1.42)
    wait(8000)
    act.cut()

    act.click(get("#tab-chat"), 0.3)
    wait(500)
    act.scene()
    wait(1300)
    act.click(get("#run-files").get_by_role("button", name="retry-timing.xlsx"))
    wait(1600)
    cell = get("#files-view .sheet td").filter(has_text="28.6 s")
    act.look(cell, 1.8, (-30, 40))
    wait(1500)
    act.click(cell)
    wait(900)
    act.look(get("#files-view").get_by_label("What should change?"), 1.8, (0, -90))
    wait(1200)
    page.keyboard.type("Why is this one so slow?", delay=60)
    wait(600)
    page.keyboard.press("Enter")
    wait(3000)
    act.cut()

    act.click(get("#close-right-btn"), 0.3)
    act.click(get("#tab-routines"), 0.3)
    wait(700)
    act.scene()
    wait(2300)
    today = page.get_by_text("Prepare the").first
    act.look(today, 1.6, (-60, -70))
    act.to(today, 1.4)
    wait(4600)
    act.cut()

    demo.meeting_state["active"], meeting_at = demo.RECORDING, time.time()
    act.click(get("#tab-meetings"), 0.3)
    wait(900)
    act.scene()
    wait(1700)
    act.look(page.get_by_text("Let's lock the retry policy").first, 1.36, (40, 110))
    wait(9500)
    act.cut()
    return act


def film(browser, folder):
    demo.meeting_state["active"] = None
    ui.machine_load.update(cpu=34, ram=52, runs=[])
    interface = ui.HTML.read_text(encoding="utf-8")
    assert interface.count("var POLL_MS = 2000;") == 1
    page = browser.new_page(viewport=SCREEN, device_scale_factor=2, color_scheme="light", locale="en-US", timezone_id="UTC")
    page.add_init_script("localStorage.setItem('dingo.theme', 'light')")
    page.set_default_timeout(8000)
    errors, frames = [], []
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.clock.install(time=START + time.time() - opened)
    page.route("**/*", respond)
    # The agents above work in seconds, so the page looks for news more often too.
    page.route("http://localhost/", lambda route, _: route.fulfill(
        body=interface.replace("var POLL_MS = 2000;", "var POLL_MS = 300;"), content_type="text/html"))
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
    recorder.send("Page.startScreencast", dict(format="jpeg", quality=94, maxWidth=2560, maxHeight=1580, everyNthFrame=4))
    act = play(page)
    recorder.send("Page.stopScreencast")
    page.close()
    if errors:
        sys.exit(f"The interface reported errors: {errors}")
    return frames, act


TITLES = """
([card, step, steps, title, text]) => {
  const css = getComputedStyle(document.documentElement), v = n => css.getPropertyValue(n).trim();
  const make = (parent, tag, style, words) => {
    const node = document.createElement(tag);
    node.style.cssText = style;
    if (words) node.textContent = words;
    return parent.appendChild(node);
  };
  const face = document.querySelector('#welcome-view svg, .brand svg, svg').cloneNode(true);
  document.body.replaceChildren();
  document.body.style.cssText = `margin:0;display:flex;align-items:center;gap:18px;height:100vh;background:${v('--bg')};color:${v('--text')};font-family:${getComputedStyle(document.body).fontFamily};` +
    (card ? 'flex-direction:column;justify-content:center;gap:14px' : 'padding:0 30px;box-sizing:border-box');
  if (card) make(document.body, 'div', `font-size:22px;font-weight:600;color:${v('--accent-text')}`, `${step} of ${steps}`);
  make(document.body, 'div', card ? 'font-size:64px;font-weight:650;letter-spacing:-.02em' : 'font-size:24px;font-weight:650', title);
  make(document.body, 'div', `font-size:${card ? 27 : 21}px;color:${v('--muted')}`, text);
  if (card) return;
  const dots = make(document.body, 'div', 'margin-left:auto;display:flex;gap:9px');
  for (let i = 1; i <= steps; i++)
    make(dots, 'i', `height:9px;border-radius:5px;width:${i === step ? 30 : 9}px;background:${v(i === step ? '--accent' : '--line-2')}`);
}
"""


def titles(browser):
    """The cards between the scenes and the lines below them, in the type of the interface."""
    cards, lines = [], []
    for step, (title, text) in enumerate(SCENES, 1):
        for card, size, into in ((True, FILM, cards), (False, (FILM[0], FILM[1] - VIEW[1]), lines)):
            page = browser.new_page(viewport=dict(width=size[0], height=size[1]), color_scheme="light")
            page.add_init_script("localStorage.setItem('dingo.theme', 'light')")
            page.route("**/*", respond)
            page.goto(ui.PRIVATE_LINK)
            page.wait_for_selector("#main-input", state="attached")
            page.evaluate(TITLES, [card, step, len(SCENES), title, text])
            into.append(Image.open(io.BytesIO(page.screenshot())).convert("RGB"))
            page.close()
    return cards, lines


def camera_at(camera, now):
    """Where the camera looks: it glides to each new place and stays there."""
    x, y, zoom = camera[0][1:]
    for at, *aim in camera[1:]:
        part = min(1, max(0, (now - at) / GLIDE))
        part = part * part * part * (part * (6 * part - 15) + 10)
        x, y, zoom = (a + (b - a) * part for a, b in zip((x, y, zoom), aim))
    half = (SCREEN["width"] / zoom / 2, SCREEN["height"] / zoom / 2)
    x = min(max(x, half[0]), SCREEN["width"] - half[0])
    y = min(max(y, half[1]), SCREEN["height"] - half[1])
    return x - half[0], y - half[1], x + half[0], y + half[1]


def edit(frames, act, cards, lines):
    """One function per picture of the film, so that they can be drawn side by side."""
    times = [t for t, _ in frames]

    def shot(scene, now):
        name = frames[max(0, bisect.bisect_right(times, now) - 1)][1]
        with Image.open(name) as picture:
            scale = picture.width / SCREEN["width"]
            box = [edge * scale for edge in camera_at(act.camera[scene], now)]
            view = picture.convert("RGB").resize(VIEW, Image.LANCZOS, box=box)
        whole = Image.new("RGB", FILM)
        whole.paste(view, (0, 0))
        whole.paste(lines[scene], (0, VIEW[1]))
        return whole

    for scene, (begin, end) in enumerate(act.cuts):
        card = cards[scene]
        steps = round(FADE * FPS)
        before = act.cuts[scene - 1][1] if scene else act.cuts[-1][1]
        for k in range(1, steps + 1):
            yield lambda k=k, s=scene, t=before: Image.blend(shot(s - 1 if s else len(cards) - 1, t), cards[s], k / (steps + 1))
        for _ in range(round(CARD * FPS)):
            yield lambda card=card: card
        for k in range(1, steps + 1):
            yield lambda k=k, s=scene, t=begin: Image.blend(cards[s], shot(s, t), k / (steps + 1))
        for k in range(int((end - begin) * FPS)):
            yield lambda s=scene, t=begin + k / FPS: shot(s, t)


class Strip:
    """Writes an animated WebP. Every picture holds only the blocks that differ from what was
    written there last, so nothing of an old picture stays and still parts cost nothing. What
    moved is written coarsely, and once more in good quality as soon as it stands still."""

    BLOCK = 16

    def __init__(self, size):
        self.size, self.parts = size, []
        self.shown = numpy.full((size[1], size[0], 3), -999, numpy.int16)
        rows, columns = -(-size[1] // self.BLOCK), -(-size[0] // self.BLOCK)
        self.coarse = numpy.zeros((rows, columns), bool)

    def blocks(self, pixels):
        rows, columns = self.coarse.shape
        whole = numpy.zeros((rows * self.BLOCK, columns * self.BLOCK), bool)
        whole[:self.size[1], :self.size[0]] = pixels
        return whole.reshape(rows, self.BLOCK, columns, self.BLOCK).any((1, 3))

    def add(self, picture, pool):
        new = numpy.asarray(picture, numpy.int16)
        difference = abs(new - self.shown).max(2)
        changed = self.blocks(difference > 3)
        moving = changed.mean() > 0.25
        if not moving and self.coarse.any():
            changed = self.coarse | self.blocks(difference > 0)
        if not changed.any():
            self.parts[-1][0] += 1
            return
        self.coarse = (self.coarse | changed) if moving else (self.coarse & ~changed)
        rows, columns = numpy.where(changed.any(1))[0], numpy.where(changed.any(0))[0]
        top, left = rows[0] * self.BLOCK, columns[0] * self.BLOCK
        bottom = min((rows[-1] + 1) * self.BLOCK, self.size[1])
        right = min((columns[-1] + 1) * self.BLOCK, self.size[0])
        mask = changed.repeat(self.BLOCK, 0).repeat(self.BLOCK, 1)[:self.size[1], :self.size[0]]
        self.shown[mask] = new[mask]
        part = new[top:bottom, left:right].astype(numpy.uint8)
        seen = mask[top:bottom, left:right]
        if not seen.all():
            # The blocks around it keep their color too, or the filler would shine through at the edge.
            near = numpy.pad(changed, 1)
            near = sum(numpy.roll(near, (y, x), (0, 1)) for y in (-1, 0, 1) for x in (-1, 0, 1))[1:-1, 1:-1] > 0
            near = near.repeat(self.BLOCK, 0).repeat(self.BLOCK, 1)[top:bottom, left:right]
            part = numpy.dstack([numpy.where(near[..., None], part, 238), seen * 255]).astype(numpy.uint8)
        data = pool.submit(self.encode, part, MOVING if moving else STILL)
        self.parts.append([1, left, top, right - left, bottom - top, data])

    @staticmethod
    def encode(part, quality):
        file = io.BytesIO()
        Image.fromarray(part).save(file, "WEBP", quality=quality, method=4)
        raw, at, kept = file.getvalue(), 12, b""
        while at < len(raw):
            name, length = raw[at:at + 4], struct.unpack("<I", raw[at + 4:at + 8])[0]
            end = at + 8 + length + length % 2
            if name in (b"ALPH", b"VP8 ", b"VP8L"):
                kept += raw[at:end]
            at = end
        return kept

    def save(self, target):
        def three(number):
            return struct.pack("<I", int(number))[:3]

        def chunk(name, data):
            return name + struct.pack("<I", len(data)) + data + b"\0" * (len(data) % 2)

        body = chunk(b"VP8X", bytes([0x12, 0, 0, 0]) + three(self.size[0] - 1) + three(self.size[1] - 1))
        body += chunk(b"ANIM", bytes(4) + struct.pack("<H", 0))
        clock = 0
        for count, left, top, width, height, data in self.parts:
            shows = round((clock + count) * 1000 / FPS) - round(clock * 1000 / FPS)
            clock += count
            body += chunk(b"ANMF", three(left // 2) + three(top // 2) + three(width - 1) + three(height - 1)
                          + three(shows) + b"\0" + data.result())
        target.write_bytes(b"RIFF" + struct.pack("<I", len(body) + 4) + b"WEBP" + body)


def main():
    target = demo.OUT / "dingo-tour.webp"
    with tempfile.TemporaryDirectory() as raw, sync_playwright() as playwright:
        chromium = playwright.chromium.launch()
        cards, lines = titles(chromium)
        frames, act = film(chromium, Path(raw))
        chromium.close()
        pictures = list(edit(frames, act, cards, lines))
        print(f"{len(frames)} frames recorded, drawing {len(pictures)}")
        strip = Strip(FILM)
        with ThreadPoolExecutor(8) as pool:
            for start in range(0, len(pictures), 48):
                for picture in pool.map(lambda draw: draw(), pictures[start:start + 48]):
                    strip.add(picture, pool)
            strip.save(target)
    size = target.stat().st_size
    print(f"{target.name}: {len(pictures) / FPS:.0f} s, {size / 1e6:.1f} MB")
    if size > LIMIT:
        sys.exit(f"{target.name} is over {LIMIT / 1e6:.1f} MB, too much for a page to load")


if __name__ == "__main__":
    main()
