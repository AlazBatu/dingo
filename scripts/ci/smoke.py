#!/usr/bin/env python3
"""Native smoke tests for the Dingo CLI, daemon, packaged sidecar and clean install.

Standard library only. Runs on macOS, Linux and Windows without a shell.
All state goes to temporary DINGO_HOME directories and loopback ports.
"""

from __future__ import annotations

import argparse
import contextlib
import http.client
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TIMEOUT = 30
REQUIRED_VERSION_KEYS = {"version", "channel", "protocol_version", "build_id"}
ALL_SUITES = ["cli", "daemon", "web", "sidecar", "clean-install"]


class SmokeFailure(Exception):
    pass


def binary_path(raw: str) -> Path:
    path = Path(raw).expanduser()
    if not path.exists() and os.name == "nt" and path.suffix.lower() != ".exe":
        candidate = path.with_name(path.name + ".exe")
        if candidate.exists():
            path = candidate
    path = path.resolve()
    if not path.is_file():
        raise SmokeFailure(f"binary not found: {path}")
    if os.name != "nt" and not os.access(path, os.X_OK):
        raise SmokeFailure(f"binary is not executable: {path}")
    return path


def binary_name() -> str:
    return "dingo.exe" if os.name == "nt" else "dingo"


@contextlib.contextmanager
def temp_dir(prefix: str):
    directory = Path(tempfile.mkdtemp(prefix=f"dingo-ci-{prefix}-"))
    try:
        yield directory
    finally:
        shutil.rmtree(directory, ignore_errors=True)


def clean_env(home: Path, path_value: Path | None = None) -> dict[str, str]:
    dropped = {
        "DINGO_BIN",
        "DINGO_WEB_URL",
        "DINGO_PROFILE",
        "DINGO_DATA_DIR",
        "DINGO_RUN_ID",
        "DINGO_UPDATE_REPO",
    }
    env = {key: value for key, value in os.environ.items() if key.upper() not in dropped}
    if path_value is not None:
        env = {key: value for key, value in env.items() if key.upper() != "PATH"}
        env["PATH"] = str(path_value)
    env["DINGO_HOME"] = str(home)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    # Keep background update checks on a closed loopback port instead of the network.
    env["DINGO_UPDATE_URL"] = "http://127.0.0.1:9/ci-smoke-no-network"
    env["NO_COLOR"] = "1"
    return env


def tail(text: str, limit: int = 1500) -> str:
    text = (text or "").strip()
    if len(text) <= limit:
        return text
    return "..." + text[-limit:]


def run_command(
    command: list[str],
    env: dict[str, str],
    cwd: Path | None = None,
    timeout: int = TIMEOUT,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    try:
        result = subprocess.run(
            command,
            cwd=str(cwd) if cwd else None,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as exc:
        raise SmokeFailure(
            f"timed out after {timeout}s: {' '.join(command)}"
        ) from exc
    except OSError as exc:
        raise SmokeFailure(f"cannot run {' '.join(command)}: {exc}") from exc
    if check and result.returncode != 0:
        raise SmokeFailure(
            f"command failed ({result.returncode}): {' '.join(command)}\n"
            f"stdout: {tail(result.stdout)}\nstderr: {tail(result.stderr)}"
        )
    return result


def parse_json_output(result: subprocess.CompletedProcess[str], label: str):
    try:
        return json.loads(result.stdout)
    except json.JSONDecodeError as exc:
        raise SmokeFailure(
            f"{label} did not print valid JSON: {exc}\n"
            f"stdout: {tail(result.stdout)}\nstderr: {tail(result.stderr)}"
        ) from exc


def check_version_payload(payload: object, label: str) -> None:
    if not isinstance(payload, dict):
        raise SmokeFailure(f"{label}: expected JSON object")
    missing = REQUIRED_VERSION_KEYS - set(payload)
    if missing:
        raise SmokeFailure(f"{label}: missing keys {sorted(missing)}")
    if not isinstance(payload.get("protocol_version"), int):
        raise SmokeFailure(f"{label}: protocol_version is not an integer")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def stop_process(proc: subprocess.Popen[str]) -> tuple[str, str]:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
    try:
        stdout, stderr = proc.communicate(timeout=5)
    except (subprocess.TimeoutExpired, ValueError):
        stdout, stderr = "", ""
    return stdout or "", stderr or ""


def http_get(port: int) -> tuple[int, bytes]:
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        connection.request("GET", "/")
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def check_web_health(
    binary: Path,
    env: dict[str, str],
    cwd: Path,
    label: str,
) -> None:
    port = free_port()
    try:
        proc = subprocess.Popen(
            [str(binary), "web", "--port", str(port)],
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError as exc:
        raise SmokeFailure(f"{label}: cannot start web server: {exc}") from exc
    deadline = time.monotonic() + TIMEOUT
    last_error = "no response yet"
    try:
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                stdout, stderr = stop_process(proc)
                raise SmokeFailure(
                    f"{label}: web server exited early ({proc.returncode})\n"
                    f"stdout: {tail(stdout)}\nstderr: {tail(stderr)}"
                )
            try:
                status, body = http_get(port)
                if status == 200 and b"<title>Dingo</title>" in body:
                    return
                last_error = f"HTTP {status}, body {len(body)} bytes"
            except OSError as exc:
                last_error = str(exc)
            time.sleep(0.2)
        stdout, stderr = stop_process(proc)
        raise SmokeFailure(
            f"{label}: web server not ready after {TIMEOUT}s ({last_error})\n"
            f"stdout: {tail(stdout)}\nstderr: {tail(stderr)}"
        )
    finally:
        if proc.poll() is None:
            stop_process(proc)


def smoke_cli(binary: Path) -> str:
    with temp_dir("cli") as root:
        home = root / "home"
        cwd = root / "cwd"
        home.mkdir()
        cwd.mkdir()
        env = clean_env(home)
        help_result = run_command([str(binary), "--help"], env, cwd)
        for token in ("web", "doctor", "serve", "version"):
            if token not in help_result.stdout.lower():
                raise SmokeFailure(f"--help does not mention {token!r}")
        version_result = run_command([str(binary), "--version"], env, cwd)
        if "dingo" not in version_result.stdout.lower():
            raise SmokeFailure(f"--version output unexpected: {version_result.stdout!r}")
        json_version = run_command([str(binary), "version", "--json"], env, cwd)
        check_version_payload(parse_json_output(json_version, "version --json"), "version --json")
        status = run_command([str(binary), "status", "--json"], env, cwd)
        payload = parse_json_output(status, "status --json")
        if payload.get("count") != 0 or payload.get("runs") != []:
            raise SmokeFailure(f"fresh status --json expected empty store: {payload!r}")
        doctor = run_command([str(binary), "doctor", "--json"], env, cwd)
        report = parse_json_output(doctor, "doctor --json")
        checks = report.get("checks")
        if not isinstance(checks, list) or not checks:
            raise SmokeFailure("doctor --json returned no checks")
        categories = {check.get("category") for check in checks if isinstance(check, dict)}
        for expected in ("daemon", "storage", "project"):
            if expected not in categories:
                raise SmokeFailure(f"doctor --json missing {expected!r} check")
    return "help, version, status, doctor"


def daemon_running(binary: Path, env: dict[str, str], cwd: Path) -> bool:
    result = run_command(
        [str(binary), "doctor", "--json"], env, cwd, timeout=15, check=False
    )
    if result.returncode != 0:
        return False
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        return False
    for check in report.get("checks", []):
        if (
            isinstance(check, dict)
            and check.get("category") == "daemon"
            and check.get("name") == "dingo-serve"
            and check.get("status") == "ok"
        ):
            return True
    return False


def smoke_daemon(binary: Path) -> str:
    with temp_dir("daemon") as root:
        home = root / "home"
        cwd = root / "cwd"
        home.mkdir()
        cwd.mkdir()
        env = clean_env(home)
        proc = subprocess.Popen(
            [str(binary), "serve"],
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        deadline = time.monotonic() + TIMEOUT
        started = False
        try:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    stdout, stderr = stop_process(proc)
                    raise SmokeFailure(
                        f"daemon exited early ({proc.returncode})\n"
                        f"stdout: {tail(stdout)}\nstderr: {tail(stderr)}"
                    )
                if daemon_running(binary, env, cwd):
                    started = True
                    break
                time.sleep(0.25)
            if not started:
                stdout, stderr = stop_process(proc)
                raise SmokeFailure(
                    f"daemon did not become ready within {TIMEOUT}s\n"
                    f"stdout: {tail(stdout)}\nstderr: {tail(stderr)}"
                )
            if not (home / "state.db").is_file():
                raise SmokeFailure("daemon did not initialize state.db in DINGO_HOME")
        finally:
            if proc.poll() is None:
                stop_process(proc)
    return "serve + doctor daemon check"


def smoke_web(binary: Path) -> str:
    with temp_dir("web") as root:
        home = root / "home"
        cwd = root / "cwd"
        home.mkdir()
        cwd.mkdir()
        env = clean_env(home)
        check_web_health(binary, env, cwd, "web")
    return "embedded Web UI HTTP 200"


def find_sidecars(root: Path) -> list[Path]:
    if not root.exists():
        raise SmokeFailure(f"package root not found: {root}")
    wanted = {binary_name()}
    if os.name == "nt":
        # Inspect a Windows package root on any host if one is supplied.
        wanted.add("dingo.exe")
    if os.name != "nt":
        wanted.add("dingo")
    found = [
        path
        for path in root.rglob("*")
        if path.is_file() and path.name in wanted
    ]
    found.sort(key=lambda path: (len(path.parts), str(path)))
    return found


def check_sidecar_binary(sidecar: Path, label: str) -> None:
    with temp_dir("sidecar") as root:
        home = root / "home"
        cwd = root / "cwd"
        home.mkdir()
        cwd.mkdir()
        env = clean_env(home, path_value=sidecar.parent)
        if "DINGO_BIN" in env:
            raise SmokeFailure(f"{label}: DINGO_BIN must not be set")
        version = run_command([str(sidecar), "version", "--json"], env, cwd)
        check_version_payload(
            parse_json_output(version, f"{label} version --json"),
            f"{label} version --json",
        )
        status = run_command([str(sidecar), "status", "--json"], env, cwd)
        payload = parse_json_output(status, f"{label} status --json")
        if payload.get("count") != 0:
            raise SmokeFailure(f"{label}: fresh status expected count 0")
        check_web_health(sidecar, env, cwd, label)


def check_speech_helper(sidecar: Path) -> str | None:
    """The macOS and Windows apps ship the dictation helper. Without a language installed it
    exits with 3, which also proves that the packaged file is a program and not a placeholder."""
    if sys.platform not in ("darwin", "win32"):
        return None
    helper = sidecar.with_name("dictation-tinyasr" + (".exe" if os.name == "nt" else ""))
    if not helper.is_file():
        raise SmokeFailure(f"speech helper not packaged: {helper}")
    with temp_dir("speech-helper") as home:
        result = run_command([str(helper), "--check"], clean_env(home, path_value=helper.parent), home, check=False)
    if result.returncode != 3:
        raise SmokeFailure(f"speech helper: expected exit code 3, got {result.returncode}: {result.stderr}")
    return helper.name


def check_meeting_recorder(sidecar: Path) -> str | None:
    """The macOS and Windows apps ship the recorder. It refuses arguments it does not know with 4,
    with or without a sound device, which a placeholder cannot do."""
    if sys.platform not in ("darwin", "win32"):
        return None
    helper = sidecar.with_name("meeting-capture" + (".exe" if os.name == "nt" else ""))
    if not helper.is_file():
        raise SmokeFailure(f"meeting recorder not packaged: {helper}")
    with temp_dir("meeting-recorder") as home:
        result = run_command([str(helper), "--mode", "none"], clean_env(home, path_value=helper.parent), home, check=False)
    if result.returncode != 4:
        raise SmokeFailure(f"meeting recorder: expected exit code 4, got {result.returncode}: {result.stderr}")
    return helper.name


def smoke_sidecar(binary: Path, package_roots: list[str]) -> str:
    if package_roots:
        checked = []
        for raw in package_roots:
            # The checks run in another directory.
            root = Path(raw).resolve()
            candidates = find_sidecars(root)
            if not candidates:
                raise SmokeFailure(f"no dingo sidecar found under package root {root}")
            sidecar = candidates[0]
            rel = sidecar.relative_to(root) if sidecar.is_relative_to(root) else sidecar
            check_sidecar_binary(sidecar, f"packaged sidecar {rel}")
            checked.append(str(rel))
            for check_helper in (check_speech_helper, check_meeting_recorder):
                helper = check_helper(sidecar)
                if helper:
                    checked.append(helper)
        return "verified packaged sidecar(s): " + ", ".join(checked)

    with temp_dir("staged-package") as package:
        sidecar = package / binary_name()
        shutil.copy2(binary, sidecar)
        if os.name != "nt":
            sidecar.chmod(0o755)
        host_name = "DingoHost.exe" if os.name == "nt" else "DingoHost"
        (package / host_name).write_bytes(b"staged desktop host placeholder")
        check_sidecar_binary(sidecar, "staged sidecar")
    return "staged sidecar layout (no DINGO_BIN, sidecar-only PATH)"


def smoke_clean_install(binary: Path) -> str:
    with temp_dir("install") as root:
        install_bin = root / "install" / "bin"
        cwd = root / "empty-project"
        home = root / "home"
        install_bin.mkdir(parents=True)
        cwd.mkdir()
        home.mkdir()
        installed = install_bin / binary_name()
        shutil.copy2(binary, installed)
        if os.name != "nt":
            installed.chmod(0o755)
        env = clean_env(home, path_value=install_bin)
        if "DINGO_BIN" in env:
            raise SmokeFailure("clean install environment still has DINGO_BIN")
        if env.get("PATH", "") != str(install_bin):
            raise SmokeFailure("clean install PATH is not limited to the install bin directory")
        version = run_command([str(installed), "--version"], env, cwd)
        if "dingo" not in version.stdout.lower():
            raise SmokeFailure("clean install --version output unexpected")
        json_version = run_command([str(installed), "version", "--json"], env, cwd)
        check_version_payload(
            parse_json_output(json_version, "clean install version --json"),
            "clean install version --json",
        )
        status = run_command([str(installed), "status", "--json"], env, cwd)
        payload = parse_json_output(status, "clean install status --json")
        if payload.get("count") != 0:
            raise SmokeFailure("clean install fresh status expected empty store")
        check_web_health(installed, env, cwd, "clean install web")
    return "clean install without DINGO_BIN (CLI + web)"


def parse_suites(raw: str) -> list[str]:
    names = [part.strip().lower() for part in raw.split(",") if part.strip()]
    if not names or "all" in names:
        return list(ALL_SUITES)
    unknown = [name for name in names if name not in ALL_SUITES]
    if unknown:
        raise SmokeFailure(f"unknown smoke suite(s): {', '.join(unknown)}")
    return names


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="path to dingo / dingo.exe")
    parser.add_argument(
        "--suite",
        default="all",
        help=f"comma-separated suites or 'all' ({', '.join(ALL_SUITES)})",
    )
    parser.add_argument(
        "--package-root",
        action="append",
        default=[],
        help="actual packaged app/deb extract root used by the sidecar suite (repeatable)",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        binary = binary_path(args.binary)
        suites = parse_suites(args.suite)
        for suite in suites:
            if suite == "cli":
                detail = smoke_cli(binary)
            elif suite == "daemon":
                detail = smoke_daemon(binary)
            elif suite == "web":
                detail = smoke_web(binary)
            elif suite == "sidecar":
                detail = smoke_sidecar(binary, args.package_root)
            elif suite == "clean-install":
                detail = smoke_clean_install(binary)
            else:  # pragma: no cover - parse_suites rejects unknown names
                raise SmokeFailure(f"unknown suite: {suite}")
            print(f"[smoke] OK {suite}: {detail}")
    except SmokeFailure as exc:
        print(f"[smoke] FAIL: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
