#!/usr/bin/env python3
"""Tests scripts/install-local.ps1 with a fake repo, fake tools, and temp folders."""
from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
import uuid
from pathlib import Path

SRC = Path(__file__).resolve().parents[2] / "scripts" / "install-local.ps1"


def find_ps() -> str | None:
    if os.name == "nt":
        return shutil.which("powershell") or shutil.which("pwsh")
    return shutil.which("pwsh")


class InstallLocalPs1Tests(unittest.TestCase):
    def setUp(self) -> None:
        self.ps = find_ps()
        if not self.ps:
            self.skipTest("PowerShell is not available")
        self.root = Path(tempfile.mkdtemp(prefix="dingo-local-ps1-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.repo = self.root / "repo"
        self.bin = self.root / "bin"
        self.local = self.root / "local"
        self.install_dir = self.local / "Dingo"
        self.keep_dir = self.local / "DingoLocalBuild"
        for d in (self.repo / "scripts" / "ci", self.repo / "desktop", self.repo / "website", self.bin, self.install_dir):
            d.mkdir(parents=True, exist_ok=True)
        self.script = self.repo / "scripts" / "install-local.ps1"
        shutil.copy2(SRC, self.script)
        self.db = self.install_dir / "dingo.db"
        self.db.write_text("keep-me")

    def run_ps(self, *args: str, **extra_env: str) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "LOCALAPPDATA": str(self.local), "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}", **extra_env}
        return subprocess.run([self.ps, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(self.script), *args], env=env, capture_output=True, text=True, errors="replace")

    def test_parses_without_errors(self) -> None:
        cmd = f"$e=$null;[void][Management.Automation.Language.Parser]::ParseFile('{self.script}',[ref]$null,[ref]$e);if($e.Count -gt 0){{$e|ForEach-Object{{Write-Error $_}};exit 1}}"
        res = subprocess.run([self.ps, "-NoProfile", "-Command", cmd], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)

    def test_help_conflict_and_nothing_to_undo(self) -> None:
        ok = self.run_ps("-Help")
        self.assertEqual(ok.returncode, 0, ok.stderr + ok.stdout)
        self.assertIn("-App", ok.stdout)
        self.assertNotEqual(self.run_ps("-App", "-Undo").returncode, 0)
        empty = self.run_ps("-Undo")
        self.assertNotEqual(empty.returncode, 0)
        self.assertIn("Nothing to undo", empty.stderr + empty.stdout)

    def test_undo_with_previous_txt_calls_website_installer(self) -> None:
        self.keep_dir.mkdir(parents=True, exist_ok=True)
        (self.keep_dir / "previous.txt").write_text("0.1.9")
        (self.keep_dir / "current.exe").write_bytes(b"v1")
        (self.repo / "website" / "install.ps1").write_text("exit 1\n")
        self.assertNotEqual(self.run_ps("-Undo").returncode, 0)
        self.assertTrue((self.keep_dir / "previous.txt").is_file() and (self.keep_dir / "current.exe").is_file())
        (self.repo / "website" / "install.ps1").write_text("exit 0\n")
        self.assertNotEqual(self.run_ps("-Undo").returncode, 0, "the app is missing, and that is no success")
        self.assertTrue((self.keep_dir / "previous.txt").is_file())
        (self.install_dir / "dingo-desktop.exe").write_text("released")
        (self.repo / "website" / "install.ps1").write_text("Set-Content -LiteralPath $env:MARKER -Value \"$($env:DINGO_VERSION)|$($env:DINGO_CLI_ONLY)|$($env:DINGO_ZIP_URL)\" -NoNewline\n")
        marker = self.root / "ver.txt"
        res = self.run_ps("-Undo", MARKER=str(marker), DINGO_CLI_ONLY="1", DINGO_ZIP_URL="https://example.invalid/x.zip")
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertEqual(marker.read_text(), "0.1.9||")
        self.assertFalse((self.keep_dir / "previous.txt").exists() or (self.keep_dir / "current.exe").exists())
        self.assertEqual((self.keep_dir / "previous.exe").read_bytes(), b"v1", "a second -Undo brings the own build back")

    def make_fake_installer(self, out: Path, tag: str, exit_code: int = 0) -> None:
        # Without a condition: PowerShell refuses code that can never run.
        write = f"File.WriteAllText(Path.Combine(d, \"dingo-desktop.exe\"), \"{tag}\");" if exit_code == 0 else ""
        src = (
            "using System; using System.IO; class P { static int Main() {"
            f" var d = Path.Combine(Environment.GetEnvironmentVariable(\"LOCALAPPDATA\"), \"Dingo\");"
            f" Directory.CreateDirectory(d);"
            f" {write}"
            f" return {exit_code}; }}" + "}"
        )
        cmd = f"Add-Type -TypeDefinition '{src}' -OutputAssembly '{out}' -OutputType ConsoleApplication"
        subprocess.run([self.ps, "-NoProfile", "-Command", cmd], check=True)

    def write_fake_cargo(self, installer: Path) -> None:
        (self.bin / "cargo.cmd").write_text(
            "@echo off\n"
            "if \"%1\"==\"build\" (\n"
            "  if not exist target\\release mkdir target\\release\n"
            "  copy /y \"%SystemRoot%\\System32\\curl.exe\" target\\release\\dingo.exe >nul\n"
            "  exit /b 0\n"
            ")\n"
            "if \"%1\"==\"tauri\" if \"%2\"==\"--version\" (echo tauri-cli 2.13.1 & exit /b 0)\n"
            "if \"%1\"==\"tauri\" if \"%2\"==\"build\" (\n"
            "  if not exist target\\release\\bundle\\nsis mkdir target\\release\\bundle\\nsis\n"
            f"  copy /y \"{installer}\" target\\release\\bundle\\nsis\\Dingo_0.2.0_x64-setup.exe >nul\n"
            "  exit /b 0\n"
            ")\n"
            "exit /b 0\n"
        )

    def make_temp_reg(self, version: str) -> str:
        key = rf"HKCU:\Software\DingoLocalBuildTest-{uuid.uuid4().hex}"
        self.addCleanup(lambda: subprocess.run([self.ps, "-NoProfile", "-Command", f"Remove-Item '{key}' -Recurse -Force -EA SilentlyContinue"], check=False))
        subprocess.run([self.ps, "-NoProfile", "-Command", f"New-Item '{key}' -Force | Out-Null; Set-ItemProperty '{key}' -Name DisplayVersion -Value '{version}'"], check=True)
        return key

    @unittest.skipUnless(os.name == "nt", "Windows CLI binary test")
    def test_cli_unchanged(self) -> None:
        self.write_fake_cargo(self.root / "unused.exe")
        cli = self.root / "out" / "dingo.exe"
        res = self.run_ps(DINGO_INSTALL_BIN=str(cli))
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertTrue(cli.is_file())
        self.assertIn("curl", res.stdout.lower())

    @unittest.skipUnless(os.name == "nt", "Windows NSIS installer and HKCU registry tests")
    def test_first_app_second_app_undo_and_failed_installer(self) -> None:
        reg_key = self.make_temp_reg("0.1.9")
        v1 = self.root / "v1.exe"
        v2 = self.root / "v2.exe"
        bad = self.root / "bad.exe"
        self.make_fake_installer(v1, "v1", 0)
        self.make_fake_installer(v2, "v2", 0)
        self.make_fake_installer(bad, "bad", 1)

        self.write_fake_cargo(v1)
        stale_dir = self.repo / "desktop" / "target" / "release" / "bundle" / "nsis"
        stale_dir.mkdir(parents=True, exist_ok=True)
        (stale_dir / "Old_0.1.0_x64-setup.exe").write_bytes(b"stale")
        r1 = self.run_ps("-App", DINGO_UNINSTALL_KEY=reg_key)
        self.assertEqual(r1.returncode, 0, r1.stderr + r1.stdout)
        self.assertEqual((self.keep_dir / "previous.txt").read_text().strip(), "0.1.9")
        self.assertEqual((self.install_dir / "dingo-desktop.exe").read_text(), "v1")
        self.assertEqual(self.db.read_text(), "keep-me")
        self.assertFalse((stale_dir / "Old_0.1.0_x64-setup.exe").exists())

        self.write_fake_cargo(bad)
        rb = self.run_ps("-App", DINGO_UNINSTALL_KEY=reg_key)
        self.assertNotEqual(rb.returncode, 0)
        self.assertIn('& "', rb.stderr + rb.stdout)
        self.assertIn('current.exe" /S', rb.stderr + rb.stdout)
        self.assertFalse((self.keep_dir / "previous.exe").exists())
        self.assertEqual((self.keep_dir / "current.exe").read_bytes(), v1.read_bytes())

        self.write_fake_cargo(v2)
        r2 = self.run_ps("-App", DINGO_UNINSTALL_KEY=reg_key)
        self.assertEqual(r2.returncode, 0, r2.stderr + r2.stdout)
        self.assertEqual((self.keep_dir / "current.exe").read_bytes(), v2.read_bytes())
        self.assertEqual((self.keep_dir / "previous.exe").read_bytes(), v1.read_bytes())
        self.assertFalse((self.keep_dir / "previous.txt").exists())

        shutil.copy2(Path(os.environ["SystemRoot"]) / "System32" / "PING.EXE", self.install_dir / "dingo.exe")
        running = subprocess.Popen([str(self.install_dir / "dingo.exe"), "-n", "60", "127.0.0.1"], stdout=subprocess.DEVNULL)
        try:
            refused = self.run_ps("-Undo", DINGO_UNINSTALL_KEY=reg_key)
        finally:
            running.kill()
            running.wait()
        self.assertIn("Dingo is open", refused.stderr + refused.stdout)
        self.assertEqual((self.install_dir / "dingo-desktop.exe").read_text(), "v2")

        u1 = self.run_ps("-Undo", DINGO_UNINSTALL_KEY=reg_key)
        self.assertEqual(u1.returncode, 0, u1.stderr + u1.stdout)
        self.assertEqual((self.install_dir / "dingo-desktop.exe").read_text(), "v1")
        self.assertEqual((self.keep_dir / "current.exe").read_bytes(), v1.read_bytes())
        self.assertEqual((self.keep_dir / "previous.exe").read_bytes(), v2.read_bytes())
        u2 = self.run_ps("-Undo", DINGO_UNINSTALL_KEY=reg_key)
        self.assertEqual(u2.returncode, 0, u2.stderr + u2.stdout)
        self.assertEqual((self.install_dir / "dingo-desktop.exe").read_text(), "v2")
        self.assertEqual(self.db.read_text(), "keep-me")


if __name__ == "__main__":
    unittest.main()
