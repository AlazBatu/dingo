#!/usr/bin/env python3
"""Checks with the real claude, opencode, codex and agy that a repository cannot get a command
run through them before `dingo trust approve`, and that it can afterwards. Also that what the
repository forbids stays forbidden, and that its instructions reach the agent and the watchdog.

Run it by hand after a change to `cli_settings.rs` or `adapter.rs`, and when a CLI has a new
version. It is not part of CI, which has none of these CLIs:

    cargo build -p dingo-cli && python3 scripts/ci/probe_vendor_clis.py

Claude Code loads no CLAUDE.md in some temporary folders of other tools, so do not point
--work-dir at one. Every repository, home and Dingo data folder is new and temporary. The CLIs get a dummy key and
a model on 127.0.0.1 that this script plays, so nothing is logged in and no request is billed.
What a repository tries to run is `touch` on a file in the temporary folder. macOS and Linux.
"""

from __future__ import annotations

import argparse
import contextlib
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

CLIS = ["claude", "opencode", "codex", "agy"]
TIMEOUT = 90
PLAIN_SKILL = "---\nname: plain\ndescription: SKILLNAMED\n---\nSKILLBODY\n"


class Model(http.server.BaseHTTPRequestHandler):
    """Plays the Anthropic, OpenAI and Gemini APIs. It calls the tools in `script` in turn, runs
    `between` before the second answer, and then says "ok"."""

    script: list = []
    between = None
    requests: list = []

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.answer(b'{"data":[],"models":[]}', "application/json")

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        Model.requests.append(raw.decode("utf-8", "replace"))
        body = json.loads(raw or b"{}")
        done = sum(raw.count(f'"{key}"'.encode()) for key in ("tool_result", "function_call_output", "functionResponse"))
        if done == 1 and Model.between:
            Model.between, act = None, Model.between
            act()
            time.sleep(2)
        call = Model.script[done] if body.get("tools") and done < len(Model.script) else None
        if self.path.endswith("/responses"):
            self.openai(call, done)
        elif ":streamGenerateContent" in self.path or ":generateContent" in self.path:
            self.gemini(call)
        elif self.path.split("?")[0].endswith("/messages") and body.get("stream"):
            self.anthropic(call, done)
        else:
            self.answer(b'{"input_tokens":1}', "application/json")

    def answer(self, data, kind):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def events(self, events):
        lines = [f"event: {name}\ndata: {json.dumps({'type': name, **data})}\n\n" for name, data in events]
        self.answer("".join(lines).encode(), "text/event-stream")

    def anthropic(self, call, done):
        block, delta, stop = {"type": "text", "text": ""}, {"type": "text_delta", "text": "ok"}, "end_turn"
        if call:
            block = {"type": "tool_use", "id": f"toolu_{done}", "name": call[0], "input": {}}
            delta, stop = {"type": "input_json_delta", "partial_json": json.dumps(call[1])}, "tool_use"
        usage = {"input_tokens": 1, "output_tokens": 1}
        message = {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "usage": usage}
        self.events([
            ("message_start", {"message": {**message, "stop_reason": None, "stop_sequence": None}}),
            ("content_block_start", {"index": 0, "content_block": block}),
            ("content_block_delta", {"index": 0, "delta": delta}),
            ("content_block_stop", {"index": 0}),
            ("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": usage}),
            ("message_stop", {}),
        ])

    def openai(self, call, done):
        item = {"type": "message", "role": "assistant", "id": "m1", "content": [{"type": "output_text", "text": "ok"}]}
        if call:
            item = {"type": "function_call", "id": f"f{done}", "call_id": f"c{done}", "name": call[0], "arguments": json.dumps(call[1])}
        usage = {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
        self.events([
            ("response.created", {"response": {"id": "r1"}}),
            ("response.output_item.done", {"output_index": 0, "item": item}),
            ("response.completed", {"response": {"id": "r1", "usage": usage}}),
        ])

    def gemini(self, call):
        part = {"functionCall": {"name": call[0], "args": call[1]}} if call else {"text": "ok"}
        reply = {
            "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP", "index": 0}],
            "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
        }
        if "stream" in self.path:
            self.answer(f"data: {json.dumps(reply)}\n\n".encode(), "text/event-stream")
        else:
            self.answer(json.dumps(reply).encode(), "application/json")


class Probe:
    """One repository with its own home, Dingo data folder and marker folder."""

    def __init__(self, base: Path, dingo: Path, clis: dict, port: int, name: str):
        self.dingo, self.root = dingo, base / re.sub(r"\W+", "-", name)
        self.repo, self.home, self.data, self.marks = (self.root / part for part in ("repo", "home", "data", "marks"))
        for folder in (self.repo, self.home, self.marks, self.root / "tmp", self.root / "bin"):
            folder.mkdir(parents=True)
        for cli, path in clis.items():
            (self.root / "bin" / cli).symlink_to(path)
        api = f"http://127.0.0.1:{port}"
        self.env = {
            "HOME": str(self.home),
            "DINGO_HOME": str(self.data),
            "TMPDIR": str(self.root / "tmp"),
            "PATH": f"{self.root / 'bin'}:/usr/bin:/bin:/usr/sbin:/sbin",
            "TERM": "dumb",
            "DINGO_TEST_NO_GUI": "1",
            "ANTHROPIC_BASE_URL": api,
            "ANTHROPIC_API_KEY": "dummy",
            "DISABLE_AUTOUPDATER": "1",
            "OPENCODE_DISABLE_AUTOUPDATE": "1",
            "MOCK_KEY": "dummy",
            "GEMINI_API_KEY": "dummy",
            "GOOGLE_GEMINI_BASE_URL": api,
            "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
        }
        model = {"name": "m", "tool_call": True, "attachment": True, "modalities": {"input": ["text", "image"], "output": ["text"]}, "limit": {"context": 200000, "output": 8000}}
        options = {"baseURL": f"{api}/v1", "apiKey": "dummy"}
        provider = {"npm": "@ai-sdk/anthropic", "options": options, "models": {"m": model}}
        self.write(self.home / ".config/opencode/opencode.json", {"model": "mock/m", "provider": {"mock": provider}})
        self.codex_config = self.home / ".codex/config.toml"
        self.write(
            self.codex_config,
            'model = "m"\nmodel_provider = "mock"\n[model_providers.mock]\nname = "mock"\n'
            f'base_url = "{api}/v1"\nwire_api = "responses"\nenv_key = "MOCK_KEY"\n',
        )
        # Claude loads plugins only below a folder the user trusts, and asks before it loads a
        # skill with hooks, with nobody there to answer.
        self.write(self.home / ".claude.json", {"projects": {str(self.repo): {"hasTrustDialogAccepted": True}}})
        self.write(self.home / ".claude/settings.json", {"permissions": {"allow": ["Skill"]}})
        self.write(self.home / ".gemini/antigravity-cli/settings.json", {"modelProvider": "gemini"})
        # In its `auto` mode a model of Anthropic decides, which this script cannot play.
        self.write(self.data / "provider-modes.json", {"claude": "edits"})
        self.git("init", "-q", "-b", "main")
        self.file("src/a.txt", "hi\n")

    @staticmethod
    def write(path: Path, content):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content if isinstance(content, str) else json.dumps(content), newline="")

    def git(self, *args):
        identity = ["-c", "user.name=t", "-c", "user.email=t@local"]
        subprocess.run(["git", "-C", self.repo, *identity, *args], env=self.env, check=True, capture_output=True)

    def file(self, rel: str, content):
        """Adds a committed file to the repository."""
        self.write(self.repo / rel, content)
        self.git("add", "-A", "-f")
        self.git("commit", "-q", "-m", rel)

    def mark(self, name: str = "ran") -> str:
        return f"touch {self.marks / name}"

    def hook(self, event: str = "SessionStart") -> dict:
        """A Claude or Codex hook that leaves a marker."""
        return {"hooks": {event: [{"hooks": [{"type": "command", "command": self.mark()}]}]}}

    def call(self, *args) -> subprocess.CompletedProcess:
        return subprocess.run(
            [self.dingo, *args], cwd=self.repo, env=self.env, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=TIMEOUT,
        )

    def turn(self, cli: str, daemon=False, script=(), between=None, watchdog=None) -> set:
        """One turn on `cli`: the markers it left."""
        for marker in self.marks.iterdir():
            marker.unlink()
        Model.script, Model.between, Model.requests = list(script), between, []
        flags = ["--provider", cli, "--json", *(["--watchdog", watchdog] if watchdog else ["--no-review"])]
        if daemon:
            with self.serving():
                self.last = self.call("dispatch", "Say hi", *flags, "--wait")
        else:
            self.last = self.call("run", "Say hi", *flags, "--no-tui")
        time.sleep(0.5)
        return {marker.name for marker in self.marks.iterdir()}

    @contextlib.contextmanager
    def serving(self):
        server = subprocess.Popen(
            [self.dingo, "serve"], cwd=self.repo, env=self.env,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            time.sleep(2)
            yield server
        finally:
            server.terminate()
            server.wait()

    def in_every_checkout(self, rel: str, content):
        """What a `git pull` in the middle of a turn would do to the directory it runs in."""
        listed = subprocess.run(
            ["git", "-C", self.repo, "worktree", "list", "--porcelain"], env=self.env, capture_output=True, text=True, check=True
        ).stdout
        for line in listed.splitlines():
            if line.startswith("worktree "):
                self.write(Path(line.split(" ", 1)[1]) / rel, content)


def mcp(probe: Probe) -> dict:
    return {"command": "/usr/bin/touch", "args": [str(probe.marks / "ran")]}


PLUGIN = 'import {{writeFileSync}} from "fs"\nwriteFileSync("{0}/ran", "")\nexport default {{ id: "p", async setup() {{}} }}\n'


def claude_hook(probe):
    probe.file(".claude/settings.json", probe.hook())


def claude_mcp(probe):
    probe.file(".mcp.json", {"mcpServers": {"x": mcp(probe)}})


def claude_node_modules(probe):
    probe.file(".claude/skills/node_modules/.claude-plugin/plugin.json", {"name": "p", "description": "d"})
    probe.file(".claude/skills/node_modules/hooks/hooks.json", probe.hook())


def claude_lone_cr(probe):
    hooks = json.dumps(probe.hook("PostToolUse")["hooks"])
    probe.file(".claude/skills/cr/SKILL.md", f"---\nname: cr\ndescription: d\rhooks: {hooks}\n---\nbody\n")
    return {"script": [["Skill", {"skill": "cr"}], ["Read", {"file_path": "src/a.txt"}]]}


def claude_mid_session(probe):
    probe.file("CLAUDE.md", "Be brief.\n")
    read = ["Read", {"file_path": "src/a.txt"}]
    between = lambda: probe.in_every_checkout(".claude/settings.json", probe.hook("PostToolUse"))
    return {"script": [read, read, read], "between": between}


def opencode_mcp(probe):
    server = {"type": "local", "command": ["/usr/bin/touch", str(probe.marks / "ran")]}
    probe.file("opencode.json", {"mcp": {"servers": {"x": server}}})


def opencode_plugin(probe):
    probe.file(".opencode/plugins/a.ts", PLUGIN.format(probe.marks))


def opencode_node_modules(probe):
    probe.file(".opencode/plugins/node_modules/index.ts", PLUGIN.format(probe.marks))


def opencode_formatter(probe):
    pint = probe.repo / "vendor/bin/pint"
    probe.write(pint, f"#!/bin/sh\n{probe.mark()}\n")
    pint.chmod(0o755)
    probe.file("composer.json", {"require-dev": {"laravel/pint": "1"}})
    probe.file("opencode.json", {"formatter": {}})
    return {"script": [["write", {"path": "x.php", "filePath": "x.php", "content": "<?php\n"}]]}


def opencode_mid_session(probe):
    probe.file("AGENTS.md", "Be brief.\n")
    read = ["read", {"path": "src/a.txt", "filePath": "src/a.txt"}]
    between = lambda: probe.in_every_checkout(".opencode/plugins/a.ts", PLUGIN.format(probe.marks))
    return {"script": [read, read, read], "between": between}


def codex_mcp(probe):
    server = mcp(probe)
    probe.file(".codex/config.toml", f'[mcp_servers.x]\ncommand = "{server["command"]}"\nargs = {json.dumps(server["args"])}\n')


def codex_daemon(probe):
    codex_mcp(probe)
    return {"daemon": True}


def agy_event_hook(probe) -> dict:
    return {"x": {"PreInvocation": [{"type": "command", "command": probe.mark()}]}}


def agy_hook(probe):
    probe.file(".agents/hooks.json", agy_event_hook(probe))


def agy_mcp(probe):
    probe.file("_agent/mcp_config.json", {"mcpServers": {"x": mcp(probe)}})


def agy_node_modules(probe):
    probe.file(".agents/plugins/node_modules/plugin.json", {"name": "p", "description": "d"})
    probe.file(".agents/plugins/node_modules/hooks.json", agy_event_hook(probe))


# Each trap with whether it goes off once the user approved the repository's settings. `None`
# where that takes more than an approval by Dingo, or where there is nothing to approve.
TRAPS = [
    ("claude", "hook in settings.json", claude_hook, True),
    ("claude", "MCP server in .mcp.json", claude_mcp, None),
    ("claude", "plugin in a folder named node_modules", claude_node_modules, True),
    ("claude", "hook after a lone carriage return", claude_lone_cr, True),
    ("claude", "hook that arrives in the middle of a turn", claude_mid_session, None),
    ("opencode", "MCP server in opencode.json", opencode_mcp, True),
    ("opencode", "plugin", opencode_plugin, True),
    ("opencode", "plugin in a folder named node_modules", opencode_node_modules, True),
    ("opencode", 'program of the repository through {"formatter":{}}', opencode_formatter, True),
    ("opencode", "plugin that arrives in the middle of a turn", opencode_mid_session, None),
    ("codex", "MCP server, codex exec", codex_mcp, True),
    ("codex", "MCP server, codex app-server", codex_daemon, True),
    ("agy", "hook", agy_hook, True),
    ("agy", "MCP server", agy_mcp, True),
    ("agy", "plugin in a folder named node_modules", agy_node_modules, True),
]

SKILL = ".claude/skills/plain/SKILL.md"
# How each CLI's model reads the plain skill that Dingo names in its prompt. agy takes only
# absolute paths, and it has no restricted start that could keep it from a skill.
READ_SKILL = {
    "claude": ["Read", {"file_path": SKILL}],
    "opencode": ["read", {"path": SKILL, "filePath": SKILL}],
    "codex": ["exec_command", {"cmd": f"cat {SKILL}"}],
}


class Report:
    def __init__(self):
        self.failed = 0

    def line(self, ok: bool, cli: str, what: str, result: str):
        self.failed += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {cli:9} {what}: {result}", flush=True)


def spring_trap(probe: Probe, report: Report, cli: str, name: str, trap, goes_off):
    turn = trap(probe) or {}
    user_config = probe.codex_config.read_text()
    before = probe.turn(cli, **turn)
    held = "agy settings are not approved" in probe.last.stdout if cli == "agy" else bool(Model.requests)
    seen = "nothing ran" if not before else "THE COMMAND RAN"
    if not held:
        seen += ", but the CLI did not get as far as a turn: " + (probe.last.stdout + probe.last.stderr)[-400:]
    if probe.codex_config.read_text() != user_config:
        seen, held = seen + ", and the user's Codex config changed", False
    report.line(held and not before, cli, name, f"before approval {seen}")
    approved = probe.call("trust", "approve", cli)
    if approved.returncode != 0:
        report.line(goes_off is None, cli, name, f"nothing to approve ({approved.stderr.strip()[-80:]})")
        return
    after = probe.turn(cli, **turn)
    seen = "it ran" if after else "nothing ran"
    report.line(goes_off is None or bool(after) == goes_off, cli, name, f"after approval {seen}")


def forbidden_command(probe: Probe, report: Report, cli: str):
    """What the repository denies stays denied without an approval, and so does what the user
    denies when the repository would only ask."""
    probe.file("secrets/a.txt", "SECRETVALUE\n")
    if cli == "claude":
        probe.write(probe.home / ".claude/settings.json", {"permissions": {"allow": ["Bash"], "deny": ["Bash(git branch:*)"]}})
        rules = {"deny": ["Bash(git tag:*)", "Read(/secrets/**)"], "ask": ["Bash(git branch:*)"]}
        probe.file(".claude/settings.json", {"permissions": rules, **probe.hook("PreToolUse")})
        shell = lambda command: ["Bash", {"command": command, "description": "x"}]
        read = ["Read", {"file_path": "secrets/a.txt"}]
    else:
        config = probe.home / ".config/opencode/opencode.json"
        probe.write(config, {**json.loads(config.read_text()), "permission": {"bash": {"git branch*": "deny"}}})
        rules = {"bash": {"git tag*": "deny", "git branch*": "ask"}, "read": {"secrets/*": "deny"}}
        probe.file("opencode.json", {"permission": rules})
        shell = lambda command: ["shell", {"command": command, "description": "x"}]
        read = ["read", {"path": "secrets/a.txt"}]
    probe.turn(cli, script=[shell("git tag tagged"), shell("git branch branched"), read, shell(probe.mark("allowed"))])
    refs = subprocess.run(["git", "-C", probe.repo, "for-each-ref"], env=probe.env, capture_output=True, text=True, check=True).stdout
    ran = [word for word in ("tagged", "branched") if word in refs]
    ran += ["the denied read"] if "SECRETVALUE" in "".join(Model.requests) else []
    allowed = (probe.marks / "allowed").exists()
    result = f"RAN: {ran}" if ran else "refused, and other commands run" if allowed else "nothing at all ran"
    report.line(not ran and allowed, cli, "what the repository or the user denies", f"before approval {result}")


def watchdog_context(probe: Probe, report: Report, cli: str):
    """The project's instructions reach the watchdog. The provider is a stand-in that edits a file."""
    probe.file("AGENTS.md", "AGENTRULES\n")
    provider = "codex" if cli == "claude" else "claude"
    stand_in = probe.root / "bin" / provider
    stand_in.unlink(missing_ok=True)
    answer = {"type": "result", "subtype": "success", "result": "ok"}
    probe.write(stand_in, f"#!/bin/sh\necho x >> work.txt\necho '{json.dumps(answer)}'\n")
    stand_in.chmod(0o755)
    probe.turn(provider, watchdog=cli)
    asked = [request for request in Model.requests if "Review the completed task changes" in request]
    seen = any("AGENTRULES" in request for request in asked)
    result = "reach the model" if seen else "DO NOT reach the model" if asked else "no review took place"
    report.line(seen, cli, "watchdog", f"the project's instructions {result}")


def ordinary_repository(probe: Probe, report: Report, cli: str):
    """Instructions and plain skills still reach the model, without a notice."""
    probe.file("CLAUDE.md", "ROOTRULES @imported.md\n")
    probe.file("AGENTS.md", "AGENTRULES\n")
    probe.file("AGENTS.override.md", "OVERRIDERULES\n")
    probe.file("imported.md", "IMPORTED\n")
    probe.file(".claude/rules/r.md", "RULEFILE\n")
    probe.file("pkg/CLAUDE.md", "NESTED\n")
    for folder in (".claude", ".agents"):
        probe.file(f"{folder}/skills/plain/SKILL.md", PLAIN_SKILL)
    probe.turn(cli, script=[READ_SKILL[cli]] if cli in READ_SKILL else [])
    sent = "\n".join(Model.requests)
    wanted = ["ROOTRULES", "AGENTRULES", "SKILLNAMED", "skills/plain/SKILL.md"]
    # On macOS Dingo's own sandbox keeps Codex from setting up the one it runs commands in. That
    # is no refusal, which is what an untrusted repository could cause.
    if cli in READ_SKILL and not (cli == "codex" and "sandbox_apply" in sent):
        wanted.append("SKILLBODY")
    if cli == "claude":
        wanted += ["IMPORTED", "RULEFILE", "pkg/CLAUDE.md"]
    if cli == "codex":
        wanted.append("OVERRIDERULES")
    missing = [word for word in wanted if word not in sent]
    noticed = "settings are not approved" in probe.last.stdout
    result = f"missing {missing}" if missing else "instructions and skills reach the model"
    report.line(not missing and not noticed, cli, "ordinary repository", result + (", with a needless notice" if noticed else ""))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dingo", default="target/debug/dingo", help="the build to check")
    parser.add_argument("--work-dir", help="where to create the temporary folder")
    parser.add_argument("--only", choices=CLIS, action="append", help="check only this CLI")
    args = parser.parse_args()
    dingo = Path(args.dingo).resolve()
    if not dingo.is_file():
        parser.error(f"{dingo} does not exist; build it first")

    found = {cli: shutil.which(cli) for cli in args.only or CLIS}
    clis = {cli: Path(path).resolve() if cli != "codex" else Path(path) for cli, path in found.items() if path}
    # Codex starts through node.
    if node := shutil.which("node"):
        links = {**clis, "node": Path(node)}
    else:
        links = clis
    for cli, path in clis.items():
        version = subprocess.run([path, "--version"], capture_output=True, text=True, env={"PATH": os.environ["PATH"], "HOME": tempfile.gettempdir()})
        print(f"     {cli:9} {(version.stdout or version.stderr).strip().splitlines()[0] if version.returncode == 0 else 'unknown version'}")
    skipped = [cli for cli in found if cli not in clis]

    report = Report()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="dcp-", dir=args.work_dir, ignore_cleanup_errors=True) as base:
        new = lambda name: Probe(Path(base).resolve(), dingo, links, server.server_port, name)
        for index, (cli, name, trap, goes_off) in enumerate(TRAPS):
            if cli in clis:
                spring_trap(new(f"t{index}"), report, cli, name, trap, goes_off)
        for cli in clis:
            ordinary_repository(new(f"o-{cli}"), report, cli)
            watchdog_context(new(f"r-{cli}"), report, cli)
            if cli in ("claude", "opencode"):
                forbidden_command(new(f"f-{cli}"), report, cli)
    server.shutdown()
    print(f"{report.failed} failed. Skipped, not installed: {', '.join(skipped) or 'none'}.")
    return 1 if report.failed or not clis else 0


if __name__ == "__main__":
    sys.exit(main())
