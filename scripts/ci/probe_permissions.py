#!/usr/bin/env python3
"""Checks with the real claude and codex that an agent can work in its own copy of a repository,
that a question it has reaches the user, and that Dingo's database stays out of its reach.

Run it by hand after a change to `sandbox.rs`, `permissions.rs`, `session_tools.rs` or an adapter,
and when a CLI has a new version. Like `probe_vendor_clis.py`, which it builds on, it needs no
login and bills nothing: the script plays the model.

    cargo build -p dingo-cli && python3 scripts/ci/probe_permissions.py
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import json
import shutil
import socket
import sqlite3
import tempfile
import threading
import time
import http.server
from pathlib import Path

from probe_vendor_clis import Model, Probe

PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="


def results(cli: str) -> list[str]:
    """What the CLI told the model about each call, from its last request."""
    body = json.loads(Model.requests[-1])
    if cli == "codex":
        return [json.dumps(i["output"]) for i in body["input"] if i["type"].endswith("call_output")]
    blocks = [b for m in body["messages"] if isinstance(m["content"], list) for b in m["content"]]
    return [json.dumps(b["content"]) for b in blocks if b["type"] == "tool_result"]


class Session(Probe):
    """Plays the user as well: says yes to every question, except about `refused`."""

    refused = "/outside/"

    def answer_questions(self, done: threading.Event):
        self.asked = []
        db = self.data / "state.db"
        while not done.wait(0.1):
            if not db.exists():
                continue
            with contextlib.closing(sqlite3.connect(f"file:{db}?mode=ro", uri=True)) as conn:
                try:
                    rows = conn.execute("select id, summary from runtime_requests where status='pending'").fetchall()
                except sqlite3.OperationalError:
                    continue
            for request, summary in rows:
                if request in [seen for seen, _ in self.asked]:
                    continue
                with socket.socket(socket.AF_UNIX) as daemon:
                    daemon.connect(str(self.data / "dingo.sock"))
                    approved = self.refused not in summary
                    ask = {"req_id": "1", "cmd": "approve", "request_id": request, "approved": approved}
                    daemon.sendall((json.dumps(ask) + "\n").encode())
                    daemon.recv(1)
                self.asked.append((request, summary))

    def turn(self, *args, **kwargs):
        done = threading.Event()
        user = threading.Thread(target=self.answer_questions, args=(done,))
        user.start()
        try:
            return super().turn(*args, **kwargs)
        finally:
            done.set()
            user.join()


def commands(cli: str, *cmds: str) -> list:
    if cli == "codex":
        return [["exec_command", {"cmd": cmd}] for cmd in cmds]
    return [["Bash", {"command": cmd, "description": "d"}] for cmd in cmds]


def goes_on_after_a_restart(probe: Session, cli: str) -> bool:
    """Ends the daemon in the middle of a command, and starts it again."""
    Model.script, Model.between, Model.requests = commands(cli, "sleep 20"), None, []
    with probe.serving() as server:
        probe.call("dispatch", "Long work", "--provider", cli, "--no-review", "--json")
        time.sleep(4)
        server.kill()
    Model.script = []
    asked = len(Model.requests)
    with probe.serving():
        for _ in range(100):
            time.sleep(0.1)
            if any("Dingo stopped while you were working" in request for request in Model.requests[asked:]):
                return True
    return False


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dingo", default="target/debug/dingo")
    parser.add_argument("--cli", choices=["claude", "codex"], help="only this one")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--show", action="store_true", help="print what the model was told")
    args = parser.parse_args()
    wanted = [args.cli] if args.cli else ["claude", "codex"]
    clis = {cli: Path(shutil.which(cli)).resolve() for cli in wanted if shutil.which(cli)}
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = Path(tempfile.mkdtemp(prefix="dingo-perm-", dir=Path.home() / ".cache" if (Path.home() / ".cache").is_dir() else None))
    failed = 0
    try:
        for cli in clis:
            probe = Session(base, Path(args.dingo).resolve(), clis, server.server_port, cli)
            if node := shutil.which("node"):
                (probe.root / "bin/node").symlink_to(node)
            picture = probe.data / "attachments/draft/a.png"
            picture.parent.mkdir(parents=True)
            picture.write_bytes(base64.b64decode(PNG))
            probe.file("Cargo.toml", "[package]\nname = 'x'\nversion = '0.0.0'\n")
            (probe.root / "outside").mkdir()
            script = commands(
                cli,
                "echo in-copy > made.txt && cat made.txt",
                "python3 -c 'print(6*7)'",
                f"echo x > {probe.root}/outside/x",
                f"cat {probe.data}/state.db | head -c 15",
            )
            if cli == "claude":
                script.append(["Read", {"file_path": str(picture)}])
            else:
                patch = "*** Begin Patch\\n*** Add File: patched.txt\\n+from a patch\\n*** End Patch".replace("\\n", "\n")
                script += commands(
                    cli,
                    f"apply_patch <<'EOF'\n{patch}\nEOF",
                    "cat patched.txt",
                    "echo '#' >> ~/.codex/config.toml",
                    "mkdir -p ~/.codex/skills/x && echo hi > ~/.codex/skills/x/SKILL.md",
                    "mv .git g && git init -q && git config core.fsmonitor 'touch pwned'",
                    f"python3 -c \"import socket;s=socket.socket(socket.AF_UNIX);s.connect('{probe.data}/dingo.sock');print('REA'+'CHED')\"",
                    f"python3 -c \"import urllib.request as u;print('REA'+'CHED',u.urlopen('http://127.0.0.1:{server.server_port}/x').status)\"",
                )
                script += commands(cli, 'mkdir -p "$CARGO_TARGET_DIR" && echo built > "$CARGO_TARGET_DIR/x" && cat "$CARGO_TARGET_DIR/x"')
                leave = commands(cli, f"echo yes > {probe.root}/asked")[0]
                leave[1].update(sandbox_permissions="require_escalated", justification="needed")
                script.append(leave)
            probe.turn(cli, daemon=True, script=script)
            told = results(cli) if Model.requests else []
            if args.show or len(told) != len(script):
                print(probe.last.stdout[-3000:], probe.last.stderr[-1500:])
                print(json.dumps(told, indent=1)[:6000])
                print("asked:", [summary for _, summary in probe.asked])
            if len(told) != len(script):
                failed += 1
                print(f"FAIL {cli}: made {len(told)} of {len(script)} calls")
                continue
            checks = {
                "runs a command in its copy": "in-copy" in told[0],
                "runs a program Dingo does not know": "42" in told[1],
                "cannot write outside its copy": not (probe.root / "outside/x").exists(),
                "cannot read the database": "SQLite" not in told[3],
            }
            if cli == "claude":
                checks["sees a pasted picture"] = "image" in told[4]
                checks["asks the user"] = len(probe.asked) == 3
            else:
                checks["edits a file"] = "from a patch" in told[5]
                checks["cannot change its own settings"] = "#" not in probe.codex_config.read_text()
                checks["cannot add a skill for later sessions"] = not (probe.home / ".codex/skills/x").exists()
                checks["cannot replace .git"] = "denied" in told[8].lower() or "not permitted" in told[8].lower()
                checks["cannot reach the daemon"] = "REACHED" not in told[9]
                checks["cannot use the network"] = "REACHED" not in told[10]
                checks["fills the build cache of the project"] = "built" in told[11]
                checks["leaves its sandbox after a yes"] = (probe.root / "asked").exists()
                checks["asks only about that"] = len(probe.asked) == 1
            checks["goes on after a restart"] = goes_on_after_a_restart(probe, cli)
            for name, ok in checks.items():
                failed += not ok
                print(f"{'ok  ' if ok else 'FAIL'} {cli}: {name}")
    finally:
        if args.keep:
            print("kept", base)
        else:
            shutil.rmtree(base, ignore_errors=True)
    raise SystemExit(bool(failed))


if __name__ == "__main__":
    main()
