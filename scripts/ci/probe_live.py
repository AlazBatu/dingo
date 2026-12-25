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
            probe.last = probe.call("dispatch", f"Look at this [image: {picture}] and go", "--worker", cli, "--no-review", "--json", "--wait")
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
            ]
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
