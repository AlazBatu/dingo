#!/usr/bin/env python3
"""Tests scripts/install-local.sh using a fake repo, fake tools, and temp targets."""
from __future__ import annotations

import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SRC = Path(__file__).resolve().parents[2] / "scripts" / "install-local.sh"
ENT_OK = "<plist><dict><key>com.apple.security.device.audio-input</key><true/></dict></plist>"
ENT_NO_MIC = "<plist><dict><key>com.apple.security.automation.apple-events</key><true/></dict></plist>"


def write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def read_ver(path: Path) -> str:
    return (path / "ver" if path.is_dir() else path).read_text().strip()


@unittest.skipIf(os.name == "nt", "install-local.sh is for macOS and Linux")
class InstallLocalShTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="dingo-local-sh-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.repo = self.root / "repo"
        self.bin = self.root / "bin"
        self.home = self.root / "home"
        self.dest = self.root / "apps"
        for d in (self.repo / "scripts" / "ci", self.repo / "desktop", self.bin, self.home, self.dest):
            d.mkdir(parents=True, exist_ok=True)
        self.script = self.repo / "scripts" / "install-local.sh"
        shutil.copy2(SRC, self.script)
        self.script.chmod(0o755)
        self.marker = self.root / "tauri_installed"
        write_exec(self.repo / "scripts" / "ci" / "install_tauri_cli.py", f"#!/usr/bin/env python3\nopen({str(self.marker)!r},'w').write('ok')\n")
        write_exec(self.bin / "df", "#!/bin/sh\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\necho \"/dev/x 9999999 0 ${FAKE_FREE_KB:-2097152} 1% /\"\n")
        write_exec(
            self.bin / "cargo",
            "#!/bin/sh\n"
            "if [ \"$1\" = build ]; then\n"
            "  mkdir -p target/release\n"
            "  printf '#!/bin/sh\\necho dingo 9.9.9\\n' > target/release/dingo\n"
            "  chmod 755 target/release/dingo\n"
            "elif [ \"$1\" = tauri ] && [ \"$2\" = --version ]; then\n"
            "  [ -n \"${FAKE_NO_TAURI:-}\" ] && exit 1\n"
            "  echo 'tauri-cli 2.13.1'\n"
            "elif [ \"$1\" = tauri ] && [ \"$2\" = build ]; then\n"
            "  if [ \"$4\" = app ]; then\n"
            "    mkdir -p target/release/bundle/macos/Dingo.app/Contents\n"
            "    echo \"${FAKE_VER:-v2}\" > target/release/bundle/macos/Dingo.app/ver\n"
            "  else\n"
            "    mkdir -p target/release/bundle/appimage\n"
            "    echo \"${FAKE_VER:-v2}\" > target/release/bundle/appimage/Dingo_0.2.0.AppImage\n"
            "  fi\n"
            "fi\n",
        )
        write_exec(
            self.bin / "codesign",
            "#!/bin/sh\n"
            "if [ \"$1\" = --verify ]; then exit \"${FAKE_SIGN_RC:-0}\"; fi\n"
            "printf '%s\\n' \"${FAKE_ENT:-" + ENT_OK + "}\"\n",
        )

    def run_sh(self, *args: str, **extra_env: str) -> subprocess.CompletedProcess[str]:
        env = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.home), **extra_env}
        return subprocess.run(["bash", str(self.script), *args], env=env, capture_output=True, text=True)

    def seed_app(self, target: Path, ver: str) -> None:
        if target.suffix == ".app":
            target.mkdir(parents=True, exist_ok=True)
            (target / "ver").write_text(ver)
        else:
            target.write_text(ver)
            target.chmod(0o755)

    def test_cli_unchanged(self) -> None:
        cli = self.dest / "dingo"
        res = self.run_sh(DINGO_INSTALL_BIN=str(cli))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), "dingo 9.9.9")
        self.assertTrue(cli.is_file())

    def test_install_keeps_old_and_undo_twice(self) -> None:
        target = self.dest / "Dingo.app"
        prev = self.dest / ".Dingo.app.previous"
        self.seed_app(target, "v1")
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="v2")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((read_ver(target), read_ver(prev)), ("v2", "v1"))
        self.assertIn("reopen", res.stdout.lower())
        # The command that it prints works as it stands, for this app and no other.
        undo = next(line for line in res.stdout.splitlines() if line.startswith("To undo: "))[len("To undo: "):]
        r0 = subprocess.run(["bash", "-c", undo], env={**os.environ, "HOME": str(self.root)}, capture_output=True, text=True)
        self.assertEqual((r0.returncode, read_ver(target)), (0, "v1"), r0.stderr)
        self.run_sh("--undo", DINGO_INSTALL_APP=str(target))
        r1 = self.run_sh("--undo", DINGO_INSTALL_APP=str(target))
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertEqual((read_ver(target), read_ver(prev)), ("v1", "v2"))
        r2 = self.run_sh("--undo", DINGO_INSTALL_APP=str(target))
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertEqual((read_ver(target), read_ver(prev)), ("v2", "v1"))

    def test_nothing_to_undo_and_wrong_ending(self) -> None:
        target = self.dest / "Dingo.app"
        res = self.run_sh("--undo", DINGO_INSTALL_APP=str(target))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Nothing to undo", res.stderr)
        for flag in ("--app", "--undo"):
            bad = self.run_sh(flag, DINGO_INSTALL_APP=str(self.dest / "Dingo.bin"))
            self.assertNotEqual(bad.returncode, 0)

    def test_a_run_that_was_cut_off_keeps_the_only_app(self) -> None:
        target, prev = self.dest / "Dingo.app", self.dest / ".Dingo.app.previous"
        self.seed_app(prev, "v1")
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="v2")
        self.assertEqual((res.returncode, read_ver(target), read_ver(prev)), (0, "v2", "v1"), res.stderr)
        shutil.rmtree(target)
        self.assertEqual(self.run_sh("--undo", DINGO_INSTALL_APP=str(target)).returncode, 0)
        self.assertEqual(read_ver(target), "v1")

    def test_first_install_offers_no_undo(self) -> None:
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(self.dest / "Dingo.app"))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("undo", res.stdout)

    def test_low_disk_and_missing_tauri_cli(self) -> None:
        target = self.dest / "Dingo.AppImage"
        low = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_FREE_KB="512000")
        self.assertNotEqual(low.returncode, 0)
        self.assertIn("500 MB", low.stderr)
        ok = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_NO_TAURI="1")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertTrue(self.marker.is_file())

    @unittest.skipUnless(sys.platform == "darwin", "codesign check runs on macOS")
    def test_bad_signature_and_missing_mic_keep_old_app(self) -> None:
        target = self.dest / "Dingo.app"
        self.seed_app(target, "v1")
        ent_false = ENT_OK.replace("<true/>", "<false/>")
        ent_comment = "<plist><dict><!-- com.apple.security.device.audio-input --></dict></plist>"
        for extra in ({"FAKE_SIGN_RC": "1"}, {"FAKE_ENT": ENT_NO_MIC}, {"FAKE_ENT": ent_false}, {"FAKE_ENT": ent_comment}):
            res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="v2", **extra)
            self.assertNotEqual(res.returncode, 0, extra)
            self.assertEqual(read_ver(target), "v1")
            self.assertFalse((self.dest / ".Dingo.app.new").exists())

    def test_failed_last_rename_restores_old_app(self) -> None:
        target = self.dest / "Dingo.app"
        self.seed_app(target, "v1")
        real_mv = shutil.which("mv")
        write_exec(self.bin / "mv", f"#!/bin/sh\nif [ \"$1\" = \"{self.dest}/.Dingo.app.new\" ] && [ \"$2\" = \"{target}\" ]; then exit 1; fi\nexec {real_mv} \"$@\"\n")
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="v2")
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(read_ver(target), "v1")
        self.assertFalse((self.dest / ".Dingo.app.new").exists())

    def test_leftover_old_package_is_not_installed(self) -> None:
        stale = self.repo / "desktop" / "target" / "release" / "bundle" / "macos" / "Old.app"
        self.seed_app(stale, "stale")
        target = self.dest / "Dingo.app"
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="fresh")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(read_ver(target), "fresh")

    def test_appimage_install_and_undo(self) -> None:
        target = self.dest / "Dingo.AppImage"
        self.seed_app(target, "img-v1")
        res = self.run_sh("--app", DINGO_INSTALL_APP=str(target), FAKE_VER="img-v2")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(read_ver(target), "img-v2")
        self.assertTrue(os.access(target, os.X_OK))
        res2 = self.run_sh("--undo", DINGO_INSTALL_APP=str(target))
        self.assertEqual(res2.returncode, 0, res2.stderr)
        self.assertEqual(read_ver(target), "img-v1")


if __name__ == "__main__":
    unittest.main()
