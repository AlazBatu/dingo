#!/usr/bin/env python3
"""Tests scripts/release.py on copies of the real files, without GitHub."""

from __future__ import annotations

import hashlib
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

import release  # noqa: E402


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for file in {f for f, _ in release.PLACES} | set(release.UNPINNED):
            (self.root / file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / file, self.root / file)

    def edit(self, file: str, old: str, new: str) -> None:
        path = self.root / file
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def test_this_checkout_names_one_version(self):
        release.check(ROOT)

    def test_bump_changes_only_the_version(self):
        old = release.check(self.root)
        before = {f: (self.root / f).read_bytes() for f, _ in release.PLACES}
        release.bump("9.8.7", self.root)
        self.assertEqual(set(release.versions(self.root).values()), {"9.8.7"})
        release.bump(old, self.root)
        self.assertEqual(before, {f: (self.root / f).read_bytes() for f, _ in release.PLACES})

    def test_a_forgotten_place_fails(self):
        version = release.check(self.root)
        self.edit("website/install.ps1", f"'{version}'", "'0.0.1'")
        with self.assertRaisesRegex(release.ReleaseError, "0.0.1  website/install.ps1"):
            release.check(self.root)

    def test_a_link_to_one_release_fails(self):
        self.edit("README.md", "dingo/releases/latest)", "dingo/releases/tag/v0.1.2)")
        with self.assertRaisesRegex(release.ReleaseError, "README.md"):
            release.check(self.root)

    def test_the_page_offers_files_that_a_release_has(self):
        page = (ROOT / "website/index.html").read_text(encoding="utf-8")
        offered = set(re.findall(r'data-file="([^"]+)"', page))
        self.assertEqual(offered, {n for n in release.ASSETS if n.startswith("dingo-desktop-")})

    def test_bump_refuses_something_else_than_a_version(self):
        with self.assertRaises(release.ReleaseError):
            release.bump("v1.0.0", self.root)

    def packages(self) -> Path:
        source = self.root / "packages"
        source.mkdir()
        lines = []
        for name in [*(n.format(v="1.2.3") for n in release.ASSETS), "BUILD-METADATA-macos.json"]:
            (source / name).write_bytes(name.encode())
            lines.append(f"{hashlib.sha256(name.encode()).hexdigest()}  {name}")
        (source / "SHA256SUMS.txt").write_text("\n".join(lines) + "\n")
        return source

    def test_assets_come_with_a_list_of_only_themselves(self):
        files = release.collect_assets(self.packages(), "1.2.3")
        self.assertEqual(len(files), len(release.ASSETS) + 1)
        names = [line.split("  ")[1] for line in files[-1].read_text().splitlines()]
        self.assertEqual(names, [f.name for f in files[:-1]])

    def test_damaged_missing_and_unexpected_assets_fail(self):
        name = release.ASSETS[0].format(v="1.2.3")
        source = self.packages()
        (source / name).write_bytes(b"damaged")
        with self.assertRaisesRegex(release.ReleaseError, "checksum mismatch"):
            release.collect_assets(source, "1.2.3")
        (source / name).unlink()
        with self.assertRaisesRegex(release.ReleaseError, "has no"):
            release.collect_assets(source, "1.2.3")
        (source / name).write_bytes(name.encode())
        (source / "dingo-cli-1.2.3-linux-arm64-unsigned.tar.gz").write_bytes(b"new")
        with self.assertRaisesRegex(release.ReleaseError, "unexpected packages"):
            release.collect_assets(source, "1.2.3")


if __name__ == "__main__":
    unittest.main()
