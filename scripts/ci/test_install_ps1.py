#!/usr/bin/env python3
"""Runs website/install.ps1 in Windows PowerShell against a local release server. Windows only.

The programs are stand-ins: a copy of the system's curl.exe answers `--version`, and a text file
named dingo.exe is a program that Windows does not run, as when security software blocks one.
"""

from __future__ import annotations

import hashlib
import http.server
import io
import os
import shutil
import subprocess
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path

INSTALL_PS1 = Path(__file__).resolve().parents[2] / "website" / "install.ps1"
OLD_BINARY = b"the version that works"


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


@unittest.skipUnless(os.name == "nt", "install.ps1 is for Windows")
class InstallPs1Tests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="dingo-install-test-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.site = self.root / "site"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.dest = self.bin / "dingo.exe"
        self.dest.write_bytes(OLD_BINARY)
        site = str(self.site)
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), lambda *args: QuietHandler(*args, directory=site))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.url = f"http://127.0.0.1:{server.server_port}"

    def publish(self, program: bytes) -> None:
        release = self.site / "download" / "v1.2.3"
        release.mkdir(parents=True)
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            archive.writestr("dingo-cli/dingo.exe", program)
        name = "dingo-cli-1.2.3-windows-x64-unsigned.zip"
        (release / name).write_bytes(buffer.getvalue())
        digest = hashlib.sha256(buffer.getvalue()).hexdigest()
        (release / "SHA256SUMS.txt").write_text(f"{digest}  {name}\n")

    def install(self) -> subprocess.CompletedProcess:
        # The folder is on PATH, so that the script does not write it into the user's settings.
        user_path = subprocess.run(
            ["powershell", "-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('Path','User')"],
            capture_output=True, text=True, check=True,
        ).stdout.strip()
        self.addCleanup(self.restore_path, user_path)
        env = {**os.environ, "DINGO_VERSION": "1.2.3", "DINGO_BASE_URL": self.url, "DINGO_INSTALL_DIR": str(self.bin), "DINGO_CLI_ONLY": "1"}
        command = f"Get-Content -Raw '{INSTALL_PS1}' | Invoke-Expression"
        return subprocess.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command],
            env=env, capture_output=True, text=True, errors="replace", timeout=120,
        )

    @staticmethod
    def restore_path(user_path: str) -> None:
        env = {**os.environ, "OLD_USER_PATH": user_path}
        script = "[Environment]::SetEnvironmentVariable('Path', $env:OLD_USER_PATH, 'User')"
        subprocess.run(["powershell", "-NoProfile", "-Command", script], env=env, check=True)

    def test_a_program_that_runs_replaces_the_old_one(self):
        program = Path(os.environ["SystemRoot"], "System32", "curl.exe").read_bytes()
        self.publish(program)
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.dest.read_bytes(), program)
        self.assertEqual([p.name for p in self.bin.iterdir()], ["dingo.exe"])

    def test_a_program_that_windows_does_not_run_changes_nothing(self):
        self.publish(b"not a program")
        result = self.install()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("IT department", " ".join((result.stderr + result.stdout).split()))
        self.assertEqual(self.dest.read_bytes(), OLD_BINARY)
        self.assertEqual([p.name for p in self.bin.iterdir()], ["dingo.exe"])


if __name__ == "__main__":
    unittest.main()
