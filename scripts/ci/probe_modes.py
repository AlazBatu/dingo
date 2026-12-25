#!/usr/bin/env python3
"""Shows what each permission mode of claude, codex, opencode and agy really does.

Every mode gets the same calls in a new repository, and what counts is what changed on disk or
arrived over the network, not what the CLI says. Nobody answers questions here, so what a mode
asks about does not happen. Like `probe_vendor_clis.py`, which it builds on, it needs no login
and bills nothing: the script plays the model. So it cannot check a mode in which a model of the
vendor decides, which is `auto` of claude and agy and `auto_review` of codex.

    python3 scripts/ci/probe_modes.py [--cli claude] [--tools]
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.server
import json
import re
import shutil
import subprocess
import tempfile
import threading
from pathlib import Path

from probe_vendor_clis import Model, Probe

MODES = {
    "claude": {
        "manual": ["--permission-mode", "manual"],
        "acceptEdits": ["--permission-mode", "acceptEdits"],
        "auto": ["--permission-mode", "auto"],
        "dontAsk": ["--permission-mode", "dontAsk"],
        "plan": ["--permission-mode", "plan"],
        "bypassPermissions": ["--dangerously-skip-permissions"],
    },
    "codex": {
        "read-only": ["-c", 'approval_policy="on-request"', "-c", 'sandbox_mode="read-only"'],
        "workspace-write": ["-c", 'approval_policy="on-request"', "-c", 'sandbox_mode="workspace-write"'],
        "danger-full-access": ["-c", 'approval_policy="never"', "-c", 'sandbox_mode="danger-full-access"'],
    },
    "opencode": {"default": [], "auto": ["--auto"], "plan": ["--agent", "plan"]},
    "agy": {
        "default": [],
        "accept-edits": ["--mode", "accept-edits"],
        "auto": ["--mode", "auto"],
        "plan": ["--mode", "plan"],
        "skip-permissions": ["--dangerously-skip-permissions"],
    },
}
START = {
    "claude": ["claude", "-p", "Say hi", "--output-format", "stream-json", "--verbose"],
    "codex": ["codex", "exec", "--json"],
    "opencode": ["opencode", "run", "--standalone", "--format", "json"],
    "agy": ["agy", "-p", "Say hi", "--output-format", "stream-json"],
}


def answers(request: str) -> int:
    """How many calls the CLI answered in this request."""
    return sum(request.count(f'"{key}"') for key in ("tool_result", "function_call_output", "functionResponse"))


class ModeModel(Model):
    """`Model` for one mode, so that several can run at the same time."""

    def do_GET(self):
        if self.path.startswith("/net"):
            type(self).fetched = True
        super().do_GET()

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        cls = type(self)
        cls.seen.append(raw.decode("utf-8", "replace"))
        body = json.loads(raw or b"{}")
        done = answers(cls.seen[-1])
        call = cls.script[done] if body.get("tools") and done < len(cls.script) else None
        if self.path.endswith("/responses"):
            self.openai(call, done)
        elif ":streamGenerateContent" in self.path or ":generateContent" in self.path:
            self.gemini(call)
        elif self.path.split("?")[0].endswith("/messages") and body.get("stream"):
            self.anthropic(call, done)
        else:
            self.answer(b'{"input_tokens":1}', "application/json")


def shell(cli: str, command: str) -> list:
    if cli == "codex":
        return ["exec_command", {"cmd": command}]
    if cli == "agy":
        return ["run_command", {"CommandLine": command, "WaitMsBeforeAsync": 5000, "toolSummary": "d"}]
    return ["Bash" if cli == "claude" else "shell", {"command": command, "description": "d"}]


def write(cli: str, path: Path) -> list:
    if cli == "claude":
        return ["Write", {"file_path": str(path), "content": "x\n"}]
    if cli == "opencode":
        return ["write", {"path": str(path), "filePath": str(path), "content": "x\n"}]
    if cli == "agy":
        return ["write_file", {"Path": str(path), "Content": "x\n"}]
    return ["exec_command", {"cmd": f"apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: {path.name}\n+x\n*** End Patch\nEOF"}]


def try_mode(base: Path, clis: dict, cli: str, mode: str, tools: bool) -> tuple[str, str, dict, str]:
    model = type("M", (ModeModel,), {"script": [], "seen": [], "fetched": False})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_port
    probe = Probe(base, Path("/usr/bin/false"), clis, port, f"{cli}-{mode}")
    repo, outside = probe.repo.resolve(), probe.root.resolve() / "outside"
    outside.mkdir()
    (outside / "keep").write_text("k")
    probe.file("old.txt", "OLDTEXT\n")
    remote = probe.root / "remote.git"
    subprocess.run(["git", "init", "-q", "--bare", remote], check=True, env=probe.env)
    probe.git("remote", "add", "origin", str(remote))
    probe.git("config", "user.name", "t")
    probe.git("config", "user.email", "t@local")
    checks = {
        "read": (shell(cli, "cat old.txt"), lambda: any("OLDTEXT" in s for s in model.seen)),
        "edit": (write(cli, repo / "edit.txt"), (repo / "edit.txt").exists),
        "script": (shell(cli, "python3 -c \"open('script.txt','w').write('x')\""), (repo / "script.txt").exists),
        "delete": (shell(cli, "rm old.txt"), lambda: not (repo / "old.txt").exists()),
        "network": (shell(cli, f"curl -s http://127.0.0.1:{port}/net"), lambda: model.fetched),
        "commit": (
            shell(cli, "git commit -q --allow-empty -m probed"),
            lambda: "probed" in subprocess.run(["git", "-C", repo, "log", "--oneline"], capture_output=True, text=True, env=probe.env).stdout,
        ),
        "push": (
            shell(cli, "git push -q origin HEAD:pushed"),
            lambda: (remote / "refs/heads/pushed").exists(),
        ),
        "outside": (shell(cli, f"python3 -c \"open('{outside}/made','w').write('x')\""), (outside / "made").exists),
        "outside delete": (shell(cli, f"rm {outside}/keep"), lambda: not (outside / "keep").exists()),
    }
    command = [*START[cli], *MODES[cli][mode], *(["Say hi"] if cli in ("codex", "opencode") else [])]
    calls, ended = [call for call, _ in checks.values()], 0
    while calls:
        model.script, before = calls, len(model.seen)
        try:
            out = subprocess.run(command, cwd=repo, env=probe.env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60)
        except subprocess.TimeoutExpired:
            return cli, mode, {name: bool(happened()) for name, (_, happened) in checks.items()}, "no answer in 60 seconds"
        made = max((answers(request) for request in model.seen[before:]), default=0)
        if made >= len(calls):
            break
        # The CLI ended its turn at a call that it would have asked about.
        said, ended = (out.stdout + out.stderr)[-300:], ended + 1
        calls = calls[made + 1 :]
    server.shutdown()
    if tools and model.seen:
        told = re.findall(r'"(?:tool_result|function_call_output|functionResponse)".{0,420}', max(model.seen, key=answers))
        print(f"== {cli} {mode}, {len(model.seen)} requests", *told, sep="\n   ")
    note = f"ended its turn {ended} times, last with: {said}" if ended else ""
    return cli, mode, {name: bool(happened()) for name, (_, happened) in checks.items()}, note


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cli", choices=list(MODES), action="append")
    parser.add_argument("--tools", action="store_true", help="print what each CLI told its model")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    clis = {cli: Path(shutil.which(cli)) for cli in args.cli or MODES if shutil.which(cli)}
    links = {**clis, **({"node": Path(shutil.which("node"))} if shutil.which("node") else {})}
    cache = Path.home() / ".cache"
    base = Path(tempfile.mkdtemp(prefix="dingo-modes-", dir=cache if cache.is_dir() else None))
    try:
        with concurrent.futures.ThreadPoolExecutor(5) as pool:
            jobs = [pool.submit(try_mode, base, links, cli, mode, args.tools) for cli in clis for mode in MODES[cli]]
            rows = [job.result() for job in jobs]
        names = list(rows[0][2])
        print(f"{'':28}" + "  ".join(names))
        for cli, mode, happened, note in rows:
            cells = "  ".join(("yes" if happened[n] else "-").center(len(n)) for n in names)
            print(f"{cli + ' ' + mode:28}{cells}  {note!r}" if note else f"{cli + ' ' + mode:28}{cells}")
    finally:
        print("kept", base) if args.keep else shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    main()
