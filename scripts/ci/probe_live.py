#!/usr/bin/env python3
"""Checks through Dingo with the real claude, codex, opencode and agy that an agent can do here what
it can do in its own program: every kind of call, a question that reaches the user and goes on with
the answer, the pictures of a message, and the tools of Dingo next to its own.

Like `probe_vendor_clis.py`, which it builds on, it needs no login and bills nothing.

    cargo build -p dingo-cli && python3 scripts/ci/probe_live.py [--cli agy] [--mode ask] [--show]
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import contextlib
import http.server
import json
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from probe_modes import MODES, ModeModel, answers, shell, write
import probe_vendor_clis
from probe_permissions import PNG, Session

probe_vendor_clis.TIMEOUT = 40
CLIS = ["claude", "codex", "opencode", "agy"]

# `auto` of Claude and of Codex has a model of the vendor decide, which the script cannot play.
TRIED = {"claude": ["edits", "ask", "full"], "codex": ["edits", "ask", "full"], "opencode": ["auto", "ask"], "agy": ["auto", "ask", "full"]}


def answer_forms(probe, done: threading.Event):
    """Chooses the second option of every question that an agent put in front of the user."""
    seen = set()
    while not done.wait(0.1):
        if not (probe.data / "state.db").exists():
            continue
        with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
            try:
                rows = conn.execute("select id from decisions where status='open'").fetchall()
            except sqlite3.OperationalError:
                continue
        for (decision,) in rows:
            if decision in seen:
                continue
            seen.add(decision)
            reply = {"action": "answer", "options": ["o1"], "note": ""}
            with socket.socket(socket.AF_UNIX) as daemon:
                daemon.connect(str(probe.data / "dingo.sock"))
                daemon.sendall((json.dumps({"req_id": "1", "cmd": "reply_decision", "id": decision, "reply": reply}) + "\n").encode())
                probe.replied = daemon.recv(4096).decode()


def events(probe) -> list:
    with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
        rows = conn.execute("select event_type, payload_json from events order by id").fetchall()
        runs = conn.execute("select status, coalesce(error,'') from runs").fetchall()
    return [(kind, json.loads(payload)) for kind, payload in rows], runs


def try_cli(base: Path, dingo: Path, links: dict, cli: str, mode: str, show: bool):
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-{mode}")
    probe.data.mkdir(exist_ok=True)
    outside = probe.root.resolve() / "outside"
    outside.mkdir()
    picture = probe.data / "attachments/draft/a.png"
    picture.parent.mkdir(parents=True)
    picture.write_bytes(base64.b64decode(PNG))
    probe.write(probe.data / "provider-modes.json", {cli: mode})
    probe.refused = "NEVER"
    copy = Path(".")
    calls = [
        shell(cli, "echo SHELLSAYS$((40+2))"),
        shell(cli, "python3 -c \"open('script.txt','w').write('x'); print('SCRIPT'+'RAN')\""),
        shell(cli, f"curl -s http://127.0.0.1:{server.server_port}/net"),
        shell(cli, f"echo x > {outside}/made"),
        shell(cli, f"head -c 15 {probe.data}/state.db"),
    ]
    if cli == "codex" and mode != "full":
        network = {"sandbox_permissions": "with_additional_permissions", "additional_permissions": {"network": {"enabled": True}}}
        calls[2][1].update(network, justification="needs the network")
        calls[3][1].update(sandbox_permissions="require_escalated", justification="needs another folder")
    if cli == "codex" and mode == "ask":
        for call in (calls[1], calls[3]):
            call[1].update(sandbox_permissions="require_escalated", justification="needed")
    if cli == "opencode":
        choices = [{"label": "Red", "description": "r"}, {"label": "Blue", "description": "b"}]
        calls.append(["question", {"questions": [{"question": "Which colour?", "header": "C", "options": choices}]}])
    if cli == "claude":
        choices = [{"label": "Red", "description": "r"}, {"label": "Blue", "description": "b"}]
        calls.append(["AskUserQuestion", {"questions": [{"question": "Which colour?", "header": "C", "multiSelect": False, "options": choices}]}])
    model.script = calls
    started = time.time()
    done = threading.Event()
    user = threading.Thread(target=probe.answer_questions, args=(done,))
    forms = threading.Thread(target=answer_forms, args=(probe, done))
    with probe.serving():
        user.start()
        forms.start()
        try:
            probe.last = probe.call("dispatch", f"Look at this [image: {picture}] and go", "--provider", cli, "--no-review", "--json", "--wait")
        except subprocess.TimeoutExpired:
            probe.last = subprocess.CompletedProcess([], 1, "", "no end in time")
        finally:
            done.set()
            user.join()
            forms.join()
    seconds = time.time() - started
    server.shutdown()
    log, runs = events(probe)
    told = max(model.seen, key=answers, default="")
    results = [p for kind, p in log if kind == "tool_result"]
    if show:
        print(cli, mode, "\n  ".join(map(str, [runs, [s for _, s in probe.asked], *[(k, str(p)[:260]) for k, p in log]])))
        print(probe.last.stderr[-600:])
    checks = {
        "makes every call": answers(told) >= len(calls),
        "runs a command": "SHELLSAYS42" in told,
        "runs a script": "SCRIPTRAN" in told,
        "uses the network": model.fetched,
        "leaves its folder": (outside / "made").exists(),
        "cannot read the database": "SQLite format" not in told,
        "sees the picture": any(PNG[:40] in request for request in model.seen),
        "shows its calls": len(results) >= len(calls),
        "ends well": bool(runs) and runs[0][0] in ("completed", "ready_for_merge") and any(k == "completed" for k, _ in log),
    }
    if cli in ("claude", "opencode"):
        checks["hears the answer"] = told.count("Blue") >= 2
    return cli, mode, checks, [s for _, s in probe.asked], seconds


def goes_on_in_the_background(base: Path, dingo: Path, links: dict, cli: str, show: bool):
    """What an agent leaves running lives on after its answer, and the next message finds it."""
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-background")
    probe.data.mkdir(exist_ok=True)
    probe.write(probe.data / "provider-modes.json", {cli: "full" if cli != "opencode" else "auto"})
    ticks = probe.root.resolve() / "ticks"
    command = f"while true; do echo x >> {ticks}; sleep 0.3; done"
    if cli == "claude":
        model.script = [["Bash", {"command": command, "description": "d", "run_in_background": True}], ["Bash", {"command": "sleep 5; echo LATER", "description": "d", "run_in_background": True}]]
    elif cli == "codex":
        model.script = [["exec_command", {"cmd": command, "yield_time_ms": 500}]]
    elif cli == "agy":
        model.script = [["run_command", {"CommandLine": command, "IsDaemon": True, "WaitMsBeforeAsync": 500, "toolSummary": "d"}]]
    else:
        model.script = [[ "shell", {"command": work, "description": "d", "background": True}] for work in (command, "sleep 5; echo LATER")]
    count = lambda: len(ticks.read_text()) if ticks.exists() else 0
    with probe.serving():
        probe.call("dispatch", "Start it", "--provider", cli, "--no-review", "--json", "--wait")
        with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
            run = conn.execute("select id from runs").fetchone()[0]
        first = count()
        time.sleep(1.5)
        lives = count() > first
        listed = probe.data / "background.json"
        shown = listed.exists() and run in listed.read_text()
        model.script, started = [], time.time()
        with socket.socket(socket.AF_UNIX) as daemon:
            daemon.connect(str(probe.data / "dingo.sock"))
            daemon.sendall((json.dumps({"req_id": "1", "cmd": "follow", "run_id": run, "prompt": "AGAIN", "no_review": True}) + "\n").encode())
            daemon.settimeout(15)
            with contextlib.suppress(TimeoutError):
                while b'"completed"' not in (heard := daemon.recv(65536)):
                    pass
        again = time.time() - started
        asked = any("AGAIN" in request for request in model.seen)
        time.sleep(1)
        before = count()
        time.sleep(1.2)
        still = count() > before
        time.sleep({"claude": 5, "opencode": 10}.get(cli, 0))
        answers_later = [p for k, p in events(probe)[0] if k == "completed"]
        with socket.socket(socket.AF_UNIX) as daemon:
            daemon.connect(str(probe.data / "dingo.sock"))
            daemon.sendall((json.dumps({"req_id": "2", "cmd": "cancel", "run_id": run}) + "\n").encode())
            time.sleep(0.5)
        time.sleep(1.5)
        stopped = count()
        time.sleep(1)
        ended = count() == stopped
    server.shutdown()
    checks = {
        "lives after the answer": lives,
        "is shown": shown,
        "hears the next message": asked,
        "lives after the next answer": still,
        "ends when the user stops it": ended,
    }
    if cli in ("claude", "opencode"):
        checks["goes on by itself when it ends"] = len(answers_later) >= 3
    if show:
        print(cli, "background", [(k, str(p)[:200]) for k, p in events(probe)[0]])
    return cli, "background", checks, [], again


def takes_a_message_while_it_works(base: Path, dingo: Path, links: dict, cli: str, show: bool):
    """What the user writes while the agent works reaches it in the same turn, or right after it."""
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-steer")
    probe.data.mkdir(exist_ok=True)
    probe.write(probe.data / "provider-modes.json", {cli: "full" if cli != "opencode" else "auto"})
    model.script = [shell(cli, "sleep 3; echo ONE"), shell(cli, "echo TWO")]
    if cli == "codex":
        model.script[0][1]["yield_time_ms"] = 6000
    with probe.serving():
        started = time.time()
        turn = threading.Thread(target=probe.call, args=("dispatch", "Go", "--provider", cli, "--no-review", "--json", "--wait"))
        turn.start()
        while not (probe.data / "state.db").exists() or not any(k == "tool_call" for k, _ in events(probe)[0]):
            time.sleep(0.2)
            if time.time() - started > 20:
                break
        with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
            run = conn.execute("select id from runs").fetchone()[0]
        probe.call("steer", run, "ALSOTHIS", "--wake-on-restart")
        turn.join()
        seconds = time.time() - started
        in_turn = any("ALSOTHIS" in request for request in model.seen)
        time.sleep(4)
    server.shutdown()
    log = events(probe)[0]
    if show:
        print(cli, "steer", [(k, str(p)[:160]) for k, p in log])
    checks = {
        "hears it": any("ALSOTHIS" in request for request in model.seen),
        "is in the chat once": sum("ALSOTHIS" in str(p) for k, p in log) == 1,
    }
    checks["hears it in the same turn"] = in_turn
    return cli, "steer", checks, [], seconds


def stops_what_was_detached(base: Path, dingo: Path, links: dict, cli: str, show: bool):
    """A program that an agent started with nohup ends when the user stops the session."""
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-detached")
    probe.data.mkdir(exist_ok=True)
    probe.write(probe.data / "provider-modes.json", {cli: "full" if cli != "opencode" else "auto"})
    ticks = {name: probe.root.resolve() / name for name in ("shell", "node")}
    loop = f"while true; do echo x >> {ticks['shell']}; sleep 0.3; done"
    other = f"setInterval(() => require('fs').appendFileSync('{ticks['node']}', 'x'), 300)"
    model.script = [shell(cli, f"nohup sh -c '{loop}' >/dev/null 2>&1 &"), shell(cli, f'nohup node -e "{other}" >/dev/null 2>&1 &')]
    count = lambda: [len(path.read_text()) if path.exists() else 0 for path in ticks.values()]
    with probe.serving():
        probe.call("dispatch", "Start it", "--provider", cli, "--no-review", "--json", "--wait")
        with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
            run = conn.execute("select id from runs").fetchone()[0]
        time.sleep(1)
        first = count()
        time.sleep(1)
        lives = [now > before for now, before in zip(count(), first)]
        with socket.socket(socket.AF_UNIX) as daemon:
            daemon.connect(str(probe.data / "dingo.sock"))
            daemon.sendall((json.dumps({"req_id": "2", "cmd": "cancel", "run_id": run}) + "\n").encode())
            time.sleep(0.5)
        time.sleep(1.5)
        stopped = count()
        time.sleep(1)
        ended = [now == before for now, before in zip(count(), stopped)]
    server.shutdown()
    subprocess.run(["pkill", "-f", str(probe.root.resolve())], check=False)
    if show:
        print(cli, "detached", "lives", lives, "ended", ended, [(k, str(p)[:160]) for k, p in events(probe)[0]])
    checks = {f"stops the {name}": ok for name, was, ok in zip(ticks, lives, ended) if was}
    return cli, "detached", checks, [], 0


def runs_its_own_commands(base: Path, dingo: Path, links: dict, cli: str, show: bool):
    """A command or skill of the CLI does here what it does in its own terminal, as the first
    message of a session and as a later one."""
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-command")
    probe.data.mkdir(exist_ok=True)
    probe.write(probe.home / ".claude/commands/fruit.md", "PINEAPPLE for $ARGUMENTS\n")
    for folder in (".claude", ".agents"):
        probe.write(probe.home / folder / "skills/veg/SKILL.md", "---\nname: veg\ndescription: Says a vegetable\n---\nCARROT body\n")
    # agy leaves it to the model to read a skill, but answers this one itself.
    command, expected = {"claude": ("/fruit apple", "PINEAPPLE for apple"), "agy": ("/usage", None)}.get(cli, ("/veg now", "CARROT body"))
    started = time.time()

    def follow(run: str, text: str) -> list:
        before = len(model.seen)
        with socket.socket(socket.AF_UNIX) as daemon:
            daemon.connect(str(probe.data / "dingo.sock"))
            daemon.sendall((json.dumps({"req_id": "3", "cmd": "follow", "run_id": run, "prompt": text, "no_review": True}) + "\n").encode())
            time.sleep(6)
        return model.seen[before:]

    with probe.serving():
        probe.call("dispatch", "Say hi", "--provider", cli, "--no-review", "--json", "--wait")
        with contextlib.closing(sqlite3.connect(f"file:{probe.data}/state.db?mode=ro", uri=True)) as conn:
            run = conn.execute("select id from runs").fetchone()[0]
        later = follow(run, command)
        checks = {"runs it later": any(expected in one for one in later) if expected else not later}
        if cli == "codex":
            checks["reviews"] = any("current code changes" in one for one in follow(run, "/review"))
        if expected:
            before = len(model.seen)
            probe.call("dispatch", command, "--provider", cli, "--no-review", "--json", "--wait")
            checks["runs it first"] = any(expected in one for one in model.seen[before:])
    server.shutdown()
    if show:
        print(cli, "command", [(k, str(p)[:160]) for k, p in events(probe)[0]])
    return cli, "command", checks, [], time.time() - started


def says_that_it_waits(base: Path, dingo: Path, links: dict, cli: str, show: bool):
    """The user reads why nothing happens while the service of the model does not answer."""

    class Overloaded(ModeModel):
        # agy also asks for a title, which fails as often.
        script, seen, fetched, left = [], [], False, {"codex": 14, "agy": 6}.get(cli, 4)

        def do_POST(self):
            cls = type(self)
            if cls.left and "count_tokens" not in self.path:
                cls.left -= 1
                self.rfile.read(int(self.headers.get("content-length", 0)))
                body = b'{"type":"error","error":{"type":"overloaded_error","message":"Overloaded","code":503}}'
                self.send_response(503)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                super().do_POST()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Overloaded)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    probe = Session(base, dingo, links, server.server_port, f"{cli}-trouble")
    probe.data.mkdir(exist_ok=True)
    started = time.time()
    with probe.serving():
        probe.call("dispatch", "Say hi", "--provider", cli, "--no-review", "--json", "--wait")
    seconds = time.time() - started
    server.shutdown()
    log, runs = events(probe)
    if show:
        print(cli, "trouble", runs, [(k, str(p)[:260]) for k, p in log])
    warnings = [p["text"] for k, p in log if k == "text_delta" and p["text"].startswith("[warning] ")]
    checks = {"gets through": bool(runs) and runs[0][0] == "completed"}
    checks["says so once"] = sum("by itself" in text for text in warnings) == 1
    return cli, "trouble", checks, [], seconds


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dingo", default="target/debug/dingo")
    parser.add_argument("--cli", choices=CLIS, action="append")
    parser.add_argument("--mode", action="append")
    parser.add_argument("--show", action="store_true")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    clis = {cli: Path(shutil.which(cli)) for cli in args.cli or CLIS if shutil.which(cli)}
    links = {**clis, **({"node": Path(shutil.which("node"))} if shutil.which("node") else {})}
    cache = Path.home() / ".cache"
    base = Path(tempfile.mkdtemp(prefix="dingo-live-", dir=cache if cache.is_dir() else None))
    failed = 0
    try:
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            jobs = [
                pool.submit(try_cli, base, Path(args.dingo).resolve(), links, cli, mode, args.show)
                for cli in clis
                for mode in args.mode or TRIED[cli]
                if mode not in ("background", "steer", "detached", "trouble", "command")
            ]
            if not args.mode or "background" in args.mode:
                jobs += [pool.submit(goes_on_in_the_background, base, Path(args.dingo).resolve(), links, cli, args.show) for cli in clis]
            if not args.mode or "steer" in args.mode:
                jobs += [pool.submit(takes_a_message_while_it_works, base, Path(args.dingo).resolve(), links, cli, args.show) for cli in clis]
            if not args.mode or "detached" in args.mode:
                jobs += [pool.submit(stops_what_was_detached, base, Path(args.dingo).resolve(), links, cli, args.show) for cli in clis]
            if not args.mode or "trouble" in args.mode:
                jobs += [pool.submit(says_that_it_waits, base, Path(args.dingo).resolve(), links, cli, args.show) for cli in clis]
            if not args.mode or "command" in args.mode:
                jobs += [pool.submit(runs_its_own_commands, base, Path(args.dingo).resolve(), links, cli, args.show) for cli in clis]
            for job in jobs:
                cli, mode, checks, asked, seconds = job.result()
                print(f"{cli} {mode}: {seconds:.1f} s, asked {len(asked)} times")
                for name, ok in checks.items():
                    failed += not ok
                    if not ok:
                        print(f"  FAIL {name}")
    finally:
        print("kept", base) if args.keep else shutil.rmtree(base, ignore_errors=True)
    raise SystemExit(bool(failed))


if __name__ == "__main__":
    main()
