"""Runs a real page in the file preview: the built `dingo web`, the real `agent-browser` and Chrome.

    cargo build -p dingo-cli
    python3 crates/dingo-cli/tests/page_run.py                          # everything, in WebKit
    python3 crates/dingo-cli/tests/page_run.py chromium uses_the_page   # one engine, the tests with these words

`cargo test` tries the same with a stand-in (`tests/page_run.rs`), so this is for whoever changes the
preview. It needs macOS, Chrome and `agent-browser`, which Settings downloads. Nothing shows on the
screen, and nothing of the user's Dingo is touched.

With `--inside-sandbox` it also works in a session of Dingo. Chrome cannot start its own sandbox
there, and `ps` is closed, so the test brings a Chrome without the first and a stand-in for the second.
"""

import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

ROOT = Path(__file__).resolve().parents[3]
KEY = "12345678-1234-4321-8123-123456789abc"
PROGRAM = "tools/agent-browser-0.45.1/agent-browser"
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"

PAGE = """<!doctype html><title>Try me</title><style>body { margin: 0; height: 3000px; font: 16px system-ui }
  * { box-sizing: border-box } body > * { position: absolute; left: 20px; width: 200px; height: 30px }
  #spin { top: 260px; width: 30px; background: teal; animation: go 1s linear infinite alternate } @keyframes go { to { transform: translateX(300px) } }</style>
<button id="count" style="top: 20px" onclick="this.textContent = ++n">0</button>
<textarea id="text" style="top: 60px"></textarea>
<select id="list" style="top: 100px"><option>One<option>Two<option>Three</select>
<button id="ask" style="top: 140px" onclick="this.textContent = prompt('Your name?', 'Nobody')">Ask</button>
<button id="hang" style="top: 180px" onclick="for (;;) {}">Hang</button><div id="spin"></div>
<script>let n = 0; window.got = {}; alert('Hello from the page');
  const out = (name, go) => { try { go().then(() => got[name] = 'reached', () => got[name] = 'refused'); } catch { got[name] = 'refused'; } };
  for (const at of ['https://example.com/', 'http://127.0.0.1:DOOR/', 'http://127.0.0.1:DINGO/']) fetch(at, { mode: 'no-cors' }).catch(() => {});
  out('hidden', () => fetch('/.env').then(r => r.ok || Promise.reject()));
  out('outside', () => fetch('/%2e%2e/outside.txt').then(r => r.ok || Promise.reject()));
  out('beside', () => fetch('beside.json').then(r => r.ok || Promise.reject()));
  try { const call = new RTCPeerConnection({ iceServers: [{ urls: 'stun:127.0.0.1:DOOR' }] }); got.ways = 0;
    call.onicecandidate = e => e.candidate && got.ways++; call.createDataChannel('x'); call.createOffer().then(o => call.setLocalDescription(o)); } catch {}
</script>"""


class Dingo:
    """A `dingo web` with one session, in a folder of its own."""

    def __init__(self):
        self.home = Path(tempfile.mkdtemp(prefix="dgpage-", dir="/tmp")).resolve()
        self.data, self.work = self.home / "data", self.home / "work"
        (self.home / "bin").mkdir()
        (self.home / "tmp").mkdir()
        self.work.mkdir()
        # Dingo also looks outside PATH, and the real CLI writes into the folder after the test.
        (self.home / "bin/opencode").write_text("#!/bin/sh\n")
        (self.home / "bin/opencode").chmod(0o755)
        program = self.data / PROGRAM
        program.parent.mkdir(parents=True)
        real = Path.home() / ".local/share/dingo" / PROGRAM
        if INSIDE:
            chrome, ps = self.home / "bin/chrome", self.home / "bin/ps"
            chrome.write_text(f'#!/bin/sh\nexec "{CHROME}" --no-sandbox "$@"\n')
            # Dingo ends only a program that lies where it put it.
            shutil.copy(real, f"{program}.real")
            program.write_text(f'#!/bin/sh\nAGENT_BROWSER_EXECUTABLE_PATH="{chrome}" exec "{program}.real" "$@"\n')
            ps.write_text(f"#!{sys.executable}\nimport sys; sys.path[:] = {sys.path!r}\n" + PS)
            for script in (chrome, program, ps):
                script.chmod(0o755)
        else:
            shutil.copy(real, program)
        (self.data / "browser-settings.json").write_text('{"enabled":true}')
        self.door = socket.create_server(("127.0.0.1", 0))
        self.knocks = 0
        threading.Thread(target=self._count, daemon=True).start()
        self.start()
        (self.home / "outside.txt").write_text("SECRET")
        (self.work / ".env").write_text("SECRET")
        (self.work / "beside.json").write_text("{}")
        self.write(PAGE)
        # The first makes the database, the second leaves out the welcome.
        for path, body in (("runs", None), ("onboarding", b'{"complete":true,"mode":"advanced"}')):
            asked = urllib.request.Request(f"http://127.0.0.1:{self.port}/api/{path}", body, {"X-Dingo-Editor": KEY})
            urllib.request.urlopen(asked, timeout=10).read()
        db = sqlite3.connect(self.data / "state.db", timeout=10)
        now = int(time.time() * 1000)
        db.execute("INSERT INTO runs (id, role_name, project_root, prompt, provider, status, merge_policy, created_at_ms, updated_at_ms) "
                   "VALUES ('session1', 'alpha', ?, 'Make a page', 'claude', 'completed', 'manual_approval', ?, ?)", (str(self.work), now, now))
        call = {"type": "tool_call", "name": "Write", "input": {"file_path": str(self.work / "try.html")}}
        db.execute("INSERT INTO events (run_id, seq, role, event_type, payload_json, created_at_ms) VALUES ('session1', 1, 'alpha', 'tool_call', ?, ?)", (json.dumps(call), now))
        db.commit()
        db.close()

    def _count(self):
        while True:
            try:
                self.door.accept()[0].close()
            except OSError:
                return
            self.knocks += 1

    def write(self, page):
        page = page.replace("DOOR", str(self.door.getsockname()[1])).replace("DINGO", str(self.port))
        (self.work / "try.html").write_text(page)

    def start(self):
        env = dict(HOME=str(self.home), DINGO_HOME=str(self.data), DINGO_EDITOR_STDIN="1", TMPDIR=f"{self.home}/tmp",
                   PATH=f"{self.home}/bin:/usr/bin:/bin")
        self.web = subprocess.Popen([ROOT / "target/debug/dingo", "web", "--port", "0"], env=env, cwd=self.work, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
        self.web.stdin.write(KEY + "\n")
        self.web.stdin.flush()
        while "listening on" not in (line := self.web.stdout.readline()):
            assert line, "dingo web did not start"
        self.port = int(re.search(r":(\d+)/", line)[1])

    def folders(self):
        return [Path(json.loads(f.read_text())["browser"]["folder"]) for f in (self.data / "browser-previews").glob("*.json")]

    def ask(self, script, folder=None):
        """Asks the page itself. The user has no such way, and neither has an agent."""
        env = dict(HOME=str(self.home), PATH="/usr/bin:/bin", AGENT_BROWSER_SOCKET_DIR=str(folder or self.folders()[0]), AGENT_BROWSER_SESSION="s")
        out = subprocess.run([Path.home() / ".local/share/dingo" / PROGRAM, "eval", "--json", script], env=env, capture_output=True, text=True, timeout=10)
        # Without an answer while the page waits with a message.
        return (json.loads(out.stdout or "{}").get("data") or {}).get("result")

    def processes(self):
        """Chromes of this Dingo. Each names its folder."""
        found = subprocess.run(["pgrep", "-f", f"{self.home}/tmp/dingo-browser-"], capture_output=True, text=True).stdout.split()
        return [int(pid) for pid in found]

    def close(self):
        self.web.kill()
        self.web.wait()
        for pid in self.processes():
            os.kill(pid, 9)
        self.door.close()
        shutil.rmtree(self.home, ignore_errors=True)


# `ps` as Dingo asks for it, from what a program may know about its own account.
PS = """import psutil, sys, time
wide = 'axww' in sys.argv
pids = psutil.pids() if wide else [int(sys.argv[-1])]
for pid in pids:
    try:
        p = psutil.Process(pid); line = ' '.join(p.cmdline())
        if 'stat=,lstart=' in sys.argv: print('S', time.ctime(p.create_time()))
        else: print(pid if wide else '', line)
    except Exception: pass
"""


def until(what, true, seconds=10):
    end = time.monotonic() + seconds
    while not (now := true()):
        assert time.monotonic() < end, f"{what} did not happen in {seconds} s"
        time.sleep(0.05)
    return now


def shot(page, name):
    if folder := os.environ.get("SHOTS"):
        page.screenshot(path=f"{folder}/{engine}-{name}.png")


def open_file(browser, dingo, width=1360, scheme="dark"):
    page = browser.new_page(viewport={"width": width, "height": 800}, color_scheme=scheme, device_scale_factor=2)
    page.set_default_timeout(10_000)
    page.problems = []
    page.on("pageerror", lambda e: page.problems.append(str(e)))
    page.goto(f"http://127.0.0.1:{dingo.port}/#bot-editor={KEY}")
    page.get_by_text("Make a page").first.click()
    page.locator("#run-files button", has_text="try.html").click()
    page.view = page.locator("#files-view")
    return page


def run(page):
    page.view.get_by_role("button", name=re.compile("Run (page|again)")).click()
    page.box = page.locator(".page-run textarea")
    expect(page.view.locator(".page-bar span")).not_to_have_text("Starting…", timeout=15_000)


def close_hello(page):
    hello = page.get_by_role("alertdialog")
    expect(hello).to_contain_text("Hello from the page")
    hello.get_by_role("button", name="Close message").click()


def test_somebody_uses_the_page(browser):
    dingo = Dingo()
    try:
        page = open_file(browser, dingo)
        expect(page.view.locator("iframe")).to_have_attribute("sandbox", "")
        shot(page, "ready")
        began = time.monotonic()
        run(page)
        print(f"  first picture after {time.monotonic() - began:.2f} s")
        expect(page.get_by_role("alertdialog")).to_be_visible()
        shot(page, "message")
        close_hello(page)
        at = lambda x, y, **how: page.box.click(position=dict(x=x, y=y), **how)
        at(60, 35)
        at(60, 35)
        until("the clicks", lambda: dingo.ask("count.textContent") == "2")
        at(60, 75)
        page.keyboard.type("çğıİöşü ĞÜŞ @ 1")
        page.keyboard.press("Enter")
        page.keyboard.type("xy")
        page.keyboard.press("Backspace")
        page.keyboard.press("ArrowLeft")
        page.keyboard.type("z")
        until("the text", lambda: dingo.ask("text.value") == "çğıİöşü ĞÜŞ @ 1\nzx")
        # A paste keeps its lines, and is one step.
        page.box.evaluate("""box => { const data = new DataTransfer(); data.setData('text/plain', '--one\\ntwo');
            box.dispatchEvent(new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true })); }""")
        until("the paste", lambda: "z--one\ntwox" in (dingo.ask("text.value") or ""))
        page.keyboard.press("Meta+a")
        until("select all", lambda: (dingo.ask("text.selectionEnd - text.selectionStart") or 0) > 20)
        page.keyboard.press("Tab")
        until("Tab", lambda: dingo.ask("document.activeElement.id") == "list")
        # The list is in the picture and can be used with the mouse.
        at(60, 115)
        until("the list", lambda: dingo.ask("list.matches(':open')"))
        page.wait_for_timeout(200)
        shot(page, "list")
        page.keyboard.press("ArrowDown")
        page.keyboard.press("Enter")
        until("the choice", lambda: dingo.ask("list.value") == "Two")
        at(60, 155)
        question = page.get_by_role("alertdialog")
        expect(question).to_contain_text("Your name?")
        question.get_by_label("Your answer").fill("Şule --x")
        question.get_by_role("button", name="Confirm").click()
        until("the answer", lambda: dingo.ask("ask.textContent") == "Şule --x")
        page.box.hover(position=dict(x=400, y=300))
        page.mouse.wheel(0, 400)
        until("scrolling", lambda: (dingo.ask("scrollY") or 0) > 100)
        page.mouse.wheel(0, -900)
        until("scrolling back", lambda: dingo.ask("scrollY") == 0)
        # Another width of the window reaches the page.
        page.set_viewport_size(dict(width=1000, height=700))
        wide = page.locator(".page-run").evaluate("n => Math.round(n.getBoundingClientRect().width)")
        until("the new width", lambda: dingo.ask("innerWidth") == wide)
        # What the page could reach.
        got = until("the answers", lambda: (g := dingo.ask("got")) and len(g) >= 4 and g)
        assert got == dict(hidden="refused", outside="refused", beside="reached", ways=0), got
        note = page.view.locator(".page-bar span")
        expect(note).to_contain_text("Blocked here: ")
        for closed in ("example.com", f"127.0.0.1:{dingo.port}", f"127.0.0.1:{dingo.door.getsockname()[1]}"):
            expect(note).to_have_attribute("title", re.compile(re.escape(closed)))
        assert dingo.knocks == 0
        shot(page, "running")
        page.box.focus()
        page.keyboard.press("Escape")
        page.keyboard.press("Escape")
        expect(page.view.get_by_role("button", name="Reload")).to_be_focused()
        # The agent changes the file.
        dingo.write(PAGE.replace("Hello from the page", "Hello again"))
        page.view.get_by_role("button", name="Reload").click()
        began = time.monotonic()
        expect(page.get_by_role("alertdialog")).to_contain_text("Hello again")
        print(f"  reloaded in {time.monotonic() - began:.2f} s")
        page.view.get_by_role("button", name="Stop").click()
        expect(page.view.locator("iframe")).to_be_visible()
        until("the end of Chrome", lambda: not dingo.processes() and not dingo.folders())
        assert not page.problems, page.problems
        page.close()
    finally:
        dingo.close()


def test_an_endless_script_holds_nothing_up(browser):
    dingo = Dingo()
    try:
        page = open_file(browser, dingo)
        run(page)
        close_hello(page)
        page.box.click(position=dict(x=60, y=195))
        page.wait_for_timeout(500)
        began = time.monotonic()
        assert page.evaluate("fetch('/').then(r => r.status)") == 200
        # Running it again does not wait for the page that hangs.
        page.view.get_by_role("button", name="Reload").click()
        expect(page.get_by_role("alertdialog")).to_contain_text("Hello from the page", timeout=10_000)
        print(f"  ran again after {time.monotonic() - began:.2f} s")
        close_hello(page)
        page.box.click(position=dict(x=60, y=195))
        page.wait_for_timeout(300)
        page.view.get_by_role("button", name="Stop").click()
        expect(page.view.locator("iframe")).to_be_visible(timeout=1000)
        until("the end of Chrome", lambda: not dingo.processes() and not dingo.folders(), 20)
        # One that hangs while it loads.
        dingo.write("<!doctype html><script>for (;;) {}</script>")
        page.view.get_by_role("button", name=re.compile("Run (page|again)")).click()
        page.wait_for_timeout(2500)
        page.view.get_by_role("button", name="Stop").click()
        # A page that hangs and gets another size ends by itself, with a reason.
        run(page)
        page.wait_for_timeout(500)
        page.set_viewport_size(dict(width=1100, height=700))
        expect(page.view.locator(".page-bar span")).to_contain_text("stopped answering", timeout=12_000)
        until("the end of Chrome", lambda: not dingo.processes() and not dingo.folders(), 20)
        assert not page.problems, page.problems
        page.close()
    finally:
        dingo.close()


def test_it_ends_with_what_shows_it(browser):
    dingo = Dingo()
    gone = lambda: not dingo.processes() and not dingo.folders()
    try:
        page = open_file(browser, dingo)
        for leave in (lambda: page.view.get_by_label("All files").click(), lambda: page.click("#close-right-btn"), lambda: page.reload()):
            run(page)
            assert dingo.processes()
            leave()
            until("the end of Chrome", gone, 12)
            page.close()
            page = open_file(browser, dingo)
        # Two at a time: closing one leaves the other.
        other = open_file(browser, dingo)
        run(page)
        run(other)
        close_hello(other)
        assert len(dingo.folders()) == 2
        page.close()
        until("the end of one", lambda: len(dingo.folders()) == 1, 12)
        other.box.click(position=dict(x=60, y=35))
        until("the click", lambda: dingo.ask("count.textContent") == "1")
        # Dingo dies and starts again. What it left behind goes at once.
        folder = dingo.folders()[0]
        dingo.web.kill()
        dingo.web.wait()
        assert dingo.processes() and folder.exists()
        dingo.start()
        until("the end of what was left", lambda: gone() and not folder.exists())
        other.close()
    finally:
        dingo.close()


def test_chrome_ends_without_dingo(browser):
    """Dingo dies and nobody starts it again."""
    dingo = Dingo()
    try:
        page = open_file(browser, dingo)
        run(page)
        dingo.web.kill()
        dingo.web.wait()
        assert dingo.processes()
        began = time.monotonic()
        until("the end of Chrome", lambda: not dingo.processes(), 55)
        print(f"  Chrome ended {time.monotonic() - began:.0f} s after Dingo")
    finally:
        dingo.close()


INSIDE = "--inside-sandbox" in sys.argv
engine = "chromium" if "chromium" in sys.argv else "webkit"

if __name__ == "__main__":
    words = [w for w in sys.argv[1:] if w not in ("webkit", "chromium", "--inside-sandbox")]
    tests = [t for name, t in list(globals().items()) if name.startswith("test_") and (not words or any(w in name for w in words))]
    assert tests, f"no test has one of these words: {words}"
    with sync_playwright() as p:
        browser = getattr(p, engine).launch(headless=True)
        for test in tests:
            began = time.monotonic()
            try:
                test(browser)
            except BaseException:
                for page in (page for context in browser.contexts for page in context.pages):
                    shot(page, "failed")
                raise
            print(f"{engine}: {test.__name__} passed in {time.monotonic() - began:.0f} s", flush=True)
        browser.close()
