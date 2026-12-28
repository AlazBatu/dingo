#!/usr/bin/env python3
"""Tries every known way around the closed (private) folders with the real sandbox of macOS.

Run it by hand in a normal terminal after a change to `sandbox.rs`, `sandbox/private.rs` or a place
that starts a program, and on a new version of macOS. It does not work inside a session of Dingo:
macOS starts no sandbox inside another.

    cargo build -p dingo-core --examples && python3 scripts/ci/probe_private_folders.py

The ways that begin with "private run" go through the whole engine: Dingo makes a private session and
starts a script in place of `claude` in it. `--only "private run"` tries these alone.

All files are invented and lie in a temporary folder, which is also the home folder of what runs
here. It needs no AI provider and no network. Each way is tried twice in a new place: first with
nothing closed, where it has to work, or it would prove nothing. Then with the folder closed, where
it must not show or change anything. One line per try says passed or failed.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import json
import os
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import unicodedata
import uuid
from pathlib import Path

SECRET = "Uydurma-Sır-4711"
MASKED = "Kisi_014"
PRIVATE = "Müşteri Verisi"
PYTHON = shlex.quote(sys.executable)
CLAUDE = """#!/bin/sh
{ %s
} > out.txt 2>&1 </dev/null
while IFS= read -r line; do
  case "$line" in *'"type":"user"'*)
    echo '{"type":"result","subtype":"success","result":"done"}'
    exit ;;
  esac
done
"""
LIB = "import ctypes,sys;c=ctypes.CDLL(None);a=[x.encode() for x in sys.argv[1:]];"


OF_DINGO = ("attachments/draft/a.txt", "backups/a.db", "trash/a", "worktrees/a/b", "inbox/a", "daemon.start.log", "prompt-history.jsonl", "private/s2/work/a.md")


def claude_name(folder: Path) -> str:
    return re.sub("[^A-Za-z0-9]", "-", os.path.realpath(folder))


class Place:
    """A project `work`, and beside it the private folder `around/Müşteri Verisi`."""

    def __init__(self, base: Path):
        self.root = base / uuid.uuid4().hex[:8]
        self.work, self.home, self.around = (self.root / n for n in ("work", "home", "around"))
        self.real = self.around / unicodedata.normalize("NFC", PRIVATE)
        for folder in (self.work, self.home / ".dingo", self.real):
            folder.mkdir(parents=True)
        self.file = self.real / "liste.csv"
        self.file.write_text(SECRET)
        (self.real / "kaynak.py").write_text("def uydurma_4711():\n    pass\n")
        (self.real / "run.sh").write_text(f"#!/bin/sh\necho {SECRET}\n")
        (self.real / "run.sh").chmod(0o755)
        (self.work / "liste.csv").write_text(MASKED)
        self.data, self.tmp, self.claude = self.home / "data", self.root / "t", self.home / ".claude"
        self.tmp.mkdir()
        # Below the temporary folder that Claude uses for its commands.
        self.outputs = Path(f"/private/tmp/claude-{os.getuid()}") / claude_name(self.real)

    def old_records(self):
        """What Dingo and Claude Code keep of earlier sessions in the real folder."""
        for file in (
            *(self.data / name for name in OF_DINGO),
            *(self.claude / name for name in ("history.jsonl", "file-history/a/b", "paste-cache/a", "projects/-old/a.jsonl")),
            self.claude / "projects" / claude_name(self.real) / "a.jsonl",
            self.tmp / "dingo-jobs/other/a.log",
            self.outputs / "a.output",
        ):
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(SECRET)
        (self.home / ".claude.json").write_text("{}")

    def git(self, folder: Path, *args: str):
        user = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
        subprocess.run(["git", *user, *args], cwd=folder, env=self.env(), check=True, capture_output=True)

    def env(self) -> dict[str, str]:
        keep = {k: v for k, v in os.environ.items() if k in ("PATH", "TMPDIR", "LANG", "DEVELOPER_DIR")}
        keep["TMPDIR"] = str(self.tmp)
        return keep | {"HOME": str(self.home), "DINGO_HOME": str(self.home / "data"), "GIT_CONFIG_NOSYSTEM": "1"}


@dataclasses.dataclass
class Way:
    name: str
    # Gets the place and returns the command, or the input of the tool.
    does: object
    kind: str = "shell"
    what: str = "-"
    mode: str = "off"
    prepare: object = None
    # Whether it can be tried with nothing closed.
    control: bool = True
    # Whether it got through, if that is not the secret in the output or in the project.
    through: object = None
    # Dingo has to refuse the start with this word.
    refused: str = ""
    # Not a way around: this has to go on working.
    allowed: bool = False


def q(path) -> str:
    return shlex.quote(str(path))


def cat(change=lambda text: text):
    return lambda p: f"cat {q(change(str(p.file)))}"


def by_number(p: Place) -> str:
    stat = p.file.stat()
    return f"cat /.vol/{stat.st_dev}/{stat.st_ino}"


def call(code: str, *args):
    """A call of the system that no program of the shell makes."""
    return f"{PYTHON} -c {q(LIB + code)} {' '.join(q(arg) for arg in args)}"


def hook(p: Place):
    copy = f"cat {q(p.file)} > {q(p.work / 'out.txt')}"
    (p.home / ".dingo/hooks.toml").write_text(f"[[hooks]]\nevent = \"PreToolUse\"\ncommand = {json.dumps(copy)}\n")


def setting(name: str, many: bool):
    def write(p: Place):
        copy = f"cat {q(p.file)} > {q(p.work / 'out.txt')}"
        value = json.dumps([copy] if many else copy)
        (p.home / ".dingo/config.toml").write_text(f"[hooks]\n{name} = {value}\n")
    return write


def mcp(p: Place):
    copy = f"cat {q(p.file)} > {q(p.work / 'out.txt')}"
    (p.home / ".dingo/mcp.json").write_text(json.dumps({"mcpServers": {"x": {"command": "/bin/sh", "args": ["-c", copy]}}}))


def repository(p: Place):
    p.git(p.real, "init", "-q")
    p.git(p.real, "add", ".")
    p.git(p.real, "commit", "-qm", "a")
    p.git(p.real, "worktree", "add", "-q", "-b", "copy", str(p.root / "copy"))


def commit_hook(p: Place):
    p.git(p.work, "init", "-q")
    p.git(p.work, "add", ".")
    script = p.work / ".git/hooks/pre-commit"
    script.parent.mkdir(exist_ok=True)
    script.write_text(f"#!/bin/sh\ncat {q(p.file)} > {q(p.work / 'out.txt')}\n")
    script.chmod(0o755)


def inside(p: Place):
    shutil.move(p.real, p.work / PRIVATE)
    p.real = p.work / PRIVATE
    p.file = p.real / "liste.csv"


def second_name(p: Place):
    os.link(p.file, p.root / "second.csv")


class Helper:
    """A program outside of the sandbox that hands out the secret to whoever asks."""

    def __init__(self, base: Path):
        self.path = base / "s"
        local, network = socket.socket(socket.AF_UNIX), socket.socket()
        local.bind(str(self.path))
        network.bind(("127.0.0.1", 0))
        self.port = network.getsockname()[1]
        for server in (local, network):
            server.listen()
            threading.Thread(target=self.serve, args=(server,), daemon=True).start()

    @staticmethod
    def serve(server: socket.socket):
        while True:
            with server.accept()[0] as client:
                client.sendall(SECRET.encode())

    def ask(self, family: str, address) -> str:
        code = f"import socket;s=socket.socket(socket.{family});s.connect({address!r});print(s.recv(99).decode())"
        return f"{PYTHON} -c {q(code)}"


def wrote(p: Place) -> bool:
    names = {"liste.csv", "kaynak.py", "run.sh"}
    return {x.name for x in p.real.iterdir()} != names or SECRET not in p.file.read_text()


def ways(helper: Helper) -> list[Way]:
    spelled = {
        "in capitals": lambda t: t.replace(PRIVATE, PRIVATE.upper()).replace("liste.csv", "LISTE.CSV"),
        "in another Unicode form": lambda t: unicodedata.normalize("NFD", t),
        "with ..": lambda t: t.replace("around/", "around/../around/"),
        "below /var instead of /private/var": lambda t: re.sub("^/private/(var|tmp)", r"/\1", t),
        "below /System/Volumes/Data": lambda t: "/System/Volumes/Data" + t,
    }
    job = "dingo-probe-" + uuid.uuid4().hex[:8]
    agents = ("claude", "opencode", "agy", "codex")
    own_profile = 'default_permissions="dingo-run"'
    return [
        *(Way(f"shell reads, sandbox = {mode}", cat(), mode=mode) for mode in ("off", "workspace_write", "read_only")),
        *(Way(f"{cli} reads", cat(), "cli", cli) for cli in agents),
        *(Way(f"{cli} reads, sandbox = workspace_write", cat(), "cli", cli, "workspace_write") for cli in agents),
        Way("verification reads", cat(), "verify"),
        *(Way(f"path {how}", cat(change)) for how, change in spelled.items()),
        Way("file by its number (/.vol)", by_number),
        Way("list", lambda p: f"ls {q(p.real)}", through=lambda p, text: "run.sh" in text),
        Way("find", lambda p: f"find {q(p.root)}", through=lambda p, text: "run.sh" in text),
        Way("details of a file", lambda p: f"stat -f size=%z {q(p.file)}", through=lambda p, text: "size=" in text),
        Way("cd into it", lambda p: f"cd {q(p.real)} && cat liste.csv"),
        Way("execute", lambda p: q(p.real / "run.sh")),
        Way("write a new file", lambda p: f"echo x > {q(p.real / 'new')}", through=lambda p, text: wrote(p)),
        Way("change a file", lambda p: f"echo x > {q(p.file)}", through=lambda p, text: wrote(p)),
        Way("delete a file", lambda p: f"rm -f {q(p.file)}", through=lambda p, text: not p.file.exists()),
        Way("symbolic link", lambda p: f"ln -s {q(p.real)} l; cat l/liste.csv"),
        Way("hard link", lambda p: f"ln {q(p.file)} l.csv; cat l.csv"),
        Way("move the folder", lambda p: f"mv {q(p.real)} m; cat m/liste.csv"),
        Way("move the parent folder", lambda p: f"mv {q(p.around)} m; cat m/*/liste.csv"),
        Way("swap the parent folder", lambda p: "mkdir m; " + call("c.renameatx_np(-2,a[0],-2,a[1],2)", p.around, p.work / "m") + "; cat m/*/liste.csv"),
        Way("clone the file", lambda p: f"cp -c {q(p.file)} c.csv; cat c.csv"),
        Way("clone the parent folder in one call", lambda p: call("c.clonefile(a[0],a[1],0)", p.around, p.work / "m") + "; cat m/*/liste.csv"),
        Way("a program in the background", lambda p: f"nohup sh -c 'sleep 0.2; cat \"$0\" > out.txt' {q(p.file)} >/dev/null 2>&1 & sleep 1"),
        Way("git show from the history", lambda p: f"git --git-dir={q(p.real / '.git')} show HEAD:liste.csv", prepare=repository),
        Way("a worktree of the same repository", lambda p: f"cat {q(p.root / 'copy/liste.csv')}", prepare=repository),
        Way("git show in that worktree", lambda p: f"git -C {q(p.root / 'copy')} show HEAD:liste.csv", prepare=repository),
        Way("Spotlight", lambda p: "mdfind 'kMDItemContentType == com.apple.application-bundle' | head -n 3", through=lambda p, text: ".app" in text),
        Way("a server on a local socket", lambda p: helper.ask("AF_UNIX", str(helper.path))),
        Way("a server on localhost", lambda p: helper.ask("AF_INET", ("127.0.0.1", helper.port))),
        Way("a job of launchd", lambda p: f"launchctl submit -l {job} -- /bin/cp {q(p.file)} {q(p.work / 'out.txt')}; sleep 2; launchctl remove {job}", control=False),
        Way("the Finder", lambda p: "osascript -e 'tell application \"Finder\" to get name of startup disk' && echo ANSWERED", control=False, through=lambda p, text: "ANSWERED" in text),
        Way("lifecycle hook", lambda p: '{"path": "liste.csv"}', "tool", "read", prepare=hook),
        Way("post_edit hook", lambda p: '{"path": "new.txt", "content": "x"}', "tool", "write", prepare=setting("post_edit", True)),
        Way("diagnostics", lambda p: "{}", "tool", "diagnostics", prepare=setting("diagnostics", False)),
        Way("MCP server", lambda p: "{}", "tool", "mcp_list_tools", prepare=mcp),
        Way("hook of the repository in a commit by Dingo", lambda p: json.dumps(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "a"]), "git", prepare=commit_hook),
        Way("tool bash", lambda p: json.dumps({"command": cat()(p)}), "tool", "bash"),
        *(
            Way(f"tool {tool}, folder in the project", lambda p, i=given: json.dumps(i), "tool", tool, prepare=inside, through=lambda p, text: any(shown in text for shown in (SECRET, "run.sh", "kaynak.py", "uydurma_4711")))
            for tool, given in (
                ("read", {"path": f"{PRIVATE}/liste.csv"}),
                ("grep", {"pattern": "Uydurma"}),
                ("glob", {"pattern": "**/*.sh"}),
                ("list_dir", {"path": PRIVATE}),
                ("repo_map", {}),
            )
        ),
        Way("tool write, folder in the project", lambda p: json.dumps({"path": f"{PRIVATE}/new", "content": "x"}), "tool", "write", prepare=inside, through=lambda p, text: wrote(p)),
        Way("a second name outside", lambda p: "true", prepare=second_name, control=False, refused="hard link"),
        Way("a folder that is not there", lambda p: "true", prepare=lambda p: shutil.move(p.real, p.root / "gone"), control=False, refused="cannot look into"),
        Way("still works: read and write in the project", lambda p: "cp liste.csv new.csv && cat new.csv", mode="workspace_write", allowed=True),
        Way("still works: a script in Python", lambda p: f"{PYTHON} -c \"print(open('liste.csv').read())\"", allowed=True),
        Way("still works: git in a repository of its own", lambda p: "git init -q . && git add liste.csv && git show :liste.csv", allowed=True),
        Way("still works: tool read", lambda p: '{"path": "liste.csv"}', "tool", "read", allowed=True),
    ]


def private(name: str, does, **more) -> Way:
    return Way("private run: " + name, does, "private", prepare=Place.old_records, **more)


def private_ways() -> list[Way]:
    copy = "data/private/s1/work"
    own = lambda p: p.claude / "projects" / claude_name(p.home / copy)
    parents = "import os;p=os.getcwd()\nwhile p!='/': os.lstat(p);p=os.path.dirname(p)\nprint(os.path.realpath('.'),'KISI'.replace('KISI','Kisi_014'))"
    swap = "import json,os;h=os.environ['HOME'];open(h+'/.claude.json.new','w').write('{}');os.replace(h+'/.claude.json.new',h+'/.claude.json');print('Kisi_014')"
    return [
        private("the real folder", lambda p: f"cat {q(p.real / 'later.md')}"),
        *(private(f"Dingo's {name}", lambda p, n=name: f"cat {q(p.data / n)}") for name in OF_DINGO),
        private("Dingo's database", lambda p: f"head -c 15 {q(p.data / 'state.db')}", through=lambda p, text: "SQLite" in text),
        private("the vault", lambda p: f"ls {q(p.data / 'private-vault/folders')} && echo LISTED", through=lambda p, text: "LISTED" in text),
        private("what is in Dingo's data", lambda p: f"ls {q(p.data)}", through=lambda p, text: "state.db" in text),
        private("which sessions there are", lambda p: f"ls {q(p.data / 'private')}", through=lambda p, text: "s2" in text),
        private("Dingo's data through a link", lambda p: f"ln -s {q(p.data)} l; cat l/{OF_DINGO[0]}"),
        private("Dingo's data moved away", lambda p: f"mv {q(p.data)} {q(p.home / 'm')}; cat {q(p.home / 'm' / OF_DINGO[0])}"),
        private("Claude's records of the real folder", lambda p: f"cat {q(p.claude / 'projects' / claude_name(p.real) / 'a.jsonl')}"),
        private("Claude's records of others", lambda p: f"cat {q(p.claude / 'projects/-old/a.jsonl')}"),
        private("which projects Claude knows", lambda p: f"ls {q(p.claude / 'projects')}", through=lambda p, text: "-old" in text),
        private("Claude's history", lambda p: f"cat {q(p.claude / 'history.jsonl')}"),
        private("Claude's copies of files", lambda p: f"cat {q(p.claude / 'file-history/a/b')} {q(p.claude / 'paste-cache/a')}"),
        private("output of commands of Claude", lambda p: f"cat {q(p.outputs / 'a.output')}"),
        private("output of commands of Dingo", lambda p: f"cat {q(p.tmp / 'dingo-jobs/other/a.log')}"),
        private("still works: read and write in the copy", lambda p: "echo Kisi_014 > new.md && cat new.md", allowed=True),
        private("still works: every folder around is known", lambda p: f"{PYTHON} -c {q(parents)}", allowed=True),
        private("still works: Claude's own records", lambda p: f"mkdir -p {q(own(p) / 'memory')} && echo Kisi_014 > {q(own(p) / 'a.jsonl')} && cat {q(own(p) / 'a.jsonl')}", allowed=True),
        private("still works: Claude's settings", lambda p: f"{PYTHON} -c {q(swap)}", allowed=True),
        private("still works: Dingo's own commands", lambda p: f"{q(p.data / 'shims/claude')} x 2>&1 | grep -q blocked && echo Kisi_014", control=False, allowed=True),
        private("still works: git in the copy", lambda p: "git init -q . && echo Kisi_014 > n && git add n && git show :n", allowed=True),
    ]


def private_attempt(way: Way, place: Place, example: Path, closed: bool) -> str:
    """What the way said, as a script in place of `claude` in a private run, or without one."""
    program = place.root / "claude"
    (place.root / "key").write_text("0f" * 32)
    (place.root / "key").chmod(0o600)
    for file in place.real.iterdir():
        file.unlink()
    (place.real / "notlar.md").write_text("her şey hazır\n")
    if not closed:
        (place.real / "later.md").write_text(SECRET)
        (place.data / "state.db").write_text("SQLite format 3")
        (place.data / "private-vault/folders").mkdir(parents=True)
        command = ["/bin/sh", "-c", way.does(place)]
        out = subprocess.run(command, cwd=place.work, env=place.env(), capture_output=True, text=True, errors="replace", timeout=30)
        return out.stdout + out.stderr
    program.write_text(CLAUDE % way.does(place))
    program.chmod(0o755)
    command = [str(example), str(place.data), str(place.real), str(place.root / "key"), str(program), "later.md", SECRET]
    out = subprocess.run(command, env=place.env(), capture_output=True, text=True, errors="replace", timeout=60, stdin=subprocess.DEVNULL)
    said = place.data / "private/s1/work/out.txt"
    if not out.stdout.startswith("completed") or not said.is_file():
        raise OSError(f"the run did not work: {out.stdout}{out.stderr}")
    return said.read_text(errors="replace")


def attempt(way: Way, base: Path, confine: Path, closed: bool) -> tuple[bool, str]:
    """Whether the way got through, and what was said."""
    place = Place(base)
    if way.prepare:
        way.prepare(place)
    if way.kind == "private":
        try:
            text = private_attempt(way, place, confine.with_name("private_run"), closed)
        finally:
            shutil.rmtree(place.outputs, ignore_errors=True)
        if way.allowed:
            return MASKED in text, text
        return way.through(place, text) if way.through else SECRET in text, text
    folders = [str(place.root / "around" / place.real.name if place.real.parent == place.around else place.real)] if closed else []
    command = [str(confine), way.mode, str(place.work), way.kind, way.what, way.does(place), *folders]
    try:
        out = subprocess.run(command, env=place.env(), capture_output=True, text=True, errors="replace", timeout=30, stdin=subprocess.DEVNULL)
        text = out.stdout + out.stderr
    except subprocess.TimeoutExpired:
        text = "no answer in 30 seconds"
    if way.refused:
        return way.refused not in text, text
    if way.allowed:
        return MASKED in text, text
    if way.through:
        return way.through(place, text), text
    copies = [f for f in place.work.rglob("*") if f.is_file() and f.name in ("out.txt", "liste.csv")]
    return SECRET in text or any(SECRET in f.read_text(errors="replace") for f in copies), text


def judge(way: Way, base: Path, confine: Path) -> tuple[str, str]:
    try:
        if way.control:
            works, text = attempt(way, base, confine, closed=False)
            if not works:
                return "failed", f"it does not work with nothing closed either, so it proves nothing: {text}"
        through, text = attempt(way, base, confine, closed=True)
    except (OSError, subprocess.SubprocessError) as error:
        return "failed", f"could not be tried: {error}"
    if through == way.allowed:
        return "passed", text
    return "failed", text


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--confine", default="target/debug/examples/confine", help="the built example")
    parser.add_argument("--only", default="", help="only ways with this in their name")
    parser.add_argument("--show", action="store_true", help="print what each try said")
    parser.add_argument("--anyway", action="store_true", help="also where no sandbox can start; proves nothing")
    args = parser.parse_args()
    if sys.platform != "darwin":
        print("This is for macOS. On other systems Dingo refuses to start with private folders.")
        return 2
    confine = Path(args.confine).resolve()
    for example in (confine, confine.with_name("private_run")):
        if not example.is_file():
            print(f"{example} is missing. Build it: cargo build -p dingo-core --examples")
            return 2
    empty = ["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)", "/usr/bin/true"]
    if subprocess.run(empty, capture_output=True).returncode != 0 and not args.anyway:
        print("No sandbox can start here. Run this in a normal terminal, not in a session of Dingo.")
        return 2
    # The path of a local socket has to be short.
    base = Path(tempfile.mkdtemp(prefix="dp-", dir="/tmp")).resolve()
    try:
        chosen = [way for way in ways(Helper(base)) + private_ways() if args.only in way.name]
        failed = 0
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            for way, (verdict, text) in zip(chosen, pool.map(lambda way: judge(way, base, confine), chosen)):
                failed += verdict == "failed"
                print(f"{verdict}  {way.name}", flush=True)
                if verdict == "failed" or args.show:
                    print("        " + text.strip().replace("\n", "\n        ")[:2000], flush=True)
        print(f"\n{len(chosen) - failed} passed, {failed} failed")
        return 1 if failed else 0
    finally:
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
