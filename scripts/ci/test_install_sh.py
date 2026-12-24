#!/usr/bin/env python3
"""Runs website/install.sh against a local release server with fixture archives."""

from __future__ import annotations

import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

INSTALL_SH = Path(__file__).resolve().parents[2] / "website" / "install.sh"
OLD_BINARY = b"#!/bin/sh\necho old\n"


def platform_tag() -> str:
    system = {"Darwin": "macos", "Linux": "linux"}[os.uname().sysname]
    arch = "arm64" if os.uname().machine in ("arm64", "aarch64") else "x64"
    return f"{system}-{arch}"


def archive_bytes(version: str, body: bytes = b"") -> bytes:
    body = body or f"#!/bin/sh\necho 'dingo {version}'\n".encode()
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        info = tarfile.TarInfo("dingo-cli/dingo")
        info.size = len(body)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(body))
    return buffer.getvalue()


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


@unittest.skipIf(os.name == "nt", "install.sh supports macOS and Linux only")
class InstallShTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="dingo-install-test-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.site = self.root / "site"
        self.site.mkdir()
        for name in ("home", "tmp", "bin"):
            (self.root / name).mkdir()
        self.dest = self.root / "bin" / "dingo"
        self.dest.write_bytes(OLD_BINARY)

        site = str(self.site)
        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), lambda *args: QuietHandler(*args, directory=site)
        )
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.url = f"http://127.0.0.1:{server.server_port}"

    def publish(self, version: str, checksums: bool = True, body: bytes = b"") -> Path:
        release = self.site / "download" / f"v{version}"
        release.mkdir(parents=True)
        archive = release / f"dingo-cli-{version}-{platform_tag()}-unsigned.tar.gz"
        archive.write_bytes(archive_bytes(version, body))
        if checksums:
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            (release / "SHA256SUMS.txt").write_text(
                f"{'0' * 64}  other-{archive.name}\n{digest}  {archive.name}\n"
            )
        return archive

    def publish_list(self, *releases: tuple[str, bool], indent: int | None = 2) -> None:
        payload = [
            {"tag_name": f"v{version}", "name": "a, b", "prerelease": pre, "assets": []}
            for version, pre in releases
        ]
        (self.site / "releases.json").write_text(json.dumps(payload, indent=indent))

    def install(self, **env: str) -> subprocess.CompletedProcess:
        base = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.root / "home"),
            "TMPDIR": str(self.root / "tmp"),
            "DINGO_INSTALL_DIR": str(self.dest.parent),
            "DINGO_BASE_URL": self.url,
            "DINGO_API_URL": f"{self.url}/releases.json",
        }
        return subprocess.run(
            ["sh", str(INSTALL_SH)],
            env={**base, **env},
            capture_output=True,
            text=True,
            timeout=60,
        )

    def assert_installed(self, result: subprocess.CompletedProcess, version: str) -> None:
        self.assertEqual(result.returncode, 0, result.stderr)
        output = subprocess.run([str(self.dest)], capture_output=True, text=True)
        self.assertEqual(output.stdout, f"dingo {version}\n")

    def assert_refused(self, result: subprocess.CompletedProcess, message: str) -> None:
        self.assertEqual(self.dest.read_bytes(), OLD_BINARY, "existing install changed")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(message, result.stderr)
        self.assertEqual([p.name for p in self.dest.parent.iterdir()], ["dingo"])
        self.assertEqual(list((self.root / "tmp").iterdir()), [])

    def test_matching_checksum_installs(self):
        self.publish("1.2.3")
        self.assert_installed(self.install(DINGO_VERSION="1.2.3"), "1.2.3")

    def test_it_says_when_the_shell_will_not_find_dingo(self):
        self.publish("1.2.3")
        folder = str(self.dest.parent)
        self.assertIn(f'export PATH="{folder}:$PATH"', self.install(DINGO_VERSION="1.2.3").stdout)
        known = self.install(DINGO_VERSION="1.2.3", PATH=f"{os.environ['PATH']}:{folder}")
        self.assertNotIn("export PATH", known.stdout)

    def test_tampered_archive_is_refused(self):
        self.publish("1.2.3").write_bytes(archive_bytes("evil"))
        self.assert_refused(self.install(DINGO_VERSION="1.2.3"), "checksum mismatch")

    def test_a_program_that_cannot_start_is_refused_with_its_error(self):
        loader = "libc.so.6: version `GLIBC_2.39' not found"
        for version, error, advice in (
            ("1.2.3", loader, "older than the ones"),
            ("1.2.4", "bad CPU type", "does not start on this computer"),
        ):
            with self.subTest(error=error):
                body = f'#!/bin/sh\necho "{error}" >&2\nexit 1\n'
                self.publish(version, body=body.replace("`", "\\`").encode())
                result = self.install(DINGO_VERSION=version)
                self.assert_refused(result, advice)
                self.assertIn(error, result.stderr)

    def test_missing_checksum_file_is_refused(self):
        self.publish("1.2.3", checksums=False)
        self.assert_refused(
            self.install(DINGO_VERSION="1.2.3"), "could not download checksums"
        )

    def test_missing_checksum_entry_is_refused(self):
        archive = self.publish("1.2.3")
        (archive.parent / "SHA256SUMS.txt").write_text(
            f"{'0' * 64}  other-{archive.name}\n"
        )
        self.assert_refused(self.install(DINGO_VERSION="1.2.3"), "no checksum for")

    def test_missing_hash_tool_is_refused(self):
        self.publish("1.2.3")
        tools = self.root / "tools"
        tools.mkdir()
        for name in (
            "sh uname curl mktemp rm tr awk tar gzip mkdir find head cp chmod mv".split()
        ):
            (tools / name).symlink_to(shutil.which(name))
        self.assert_refused(
            self.install(DINGO_VERSION="1.2.3", PATH=str(tools)),
            "sha256sum or shasum is required",
        )

    def test_latest_prefers_newest_stable_release(self):
        for version in ("2.0.0-beta.1", "1.2.3", "1.0.0"):
            self.publish(version)
        for indent in (2, None):
            with self.subTest(indent=indent):
                self.publish_list(
                    ("2.0.0-beta.1", True), ("1.2.3", False), ("1.0.0", False), indent=indent
                )
                self.assert_installed(self.install(DINGO_VERSION="latest"), "1.2.3")

    def test_latest_uses_newest_prerelease_when_nothing_is_stable(self):
        for version in ("0.1.0-beta.2", "0.1.0-beta.1"):
            self.publish(version)
        self.publish_list(("0.1.0-beta.2", True), ("0.1.0-beta.1", True))
        self.assert_installed(self.install(DINGO_VERSION="latest"), "0.1.0-beta.2")

    def test_latest_without_releases_is_refused(self):
        self.publish_list()
        self.assert_refused(self.install(DINGO_VERSION="latest"), "no published release")

    def test_custom_tarball_url_needs_checksum_or_opt_out(self):
        archive = self.publish("1.2.3", checksums=False)
        url = f"{self.url}/{archive.relative_to(self.site)}"
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()

        self.assert_refused(self.install(DINGO_TARBALL_URL=url), "needs DINGO_SHA256")
        self.assert_refused(
            self.install(DINGO_TARBALL_URL=url, DINGO_SHA256="0" * 64), "checksum mismatch"
        )
        self.assert_installed(
            self.install(DINGO_TARBALL_URL=url, DINGO_SHA256=digest.upper()), "1.2.3"
        )
        self.dest.write_bytes(OLD_BINARY)
        opted_out = self.install(DINGO_TARBALL_URL=url, DINGO_SKIP_CHECKSUM="1")
        self.assert_installed(opted_out, "1.2.3")
        self.assertIn("UNVERIFIED", opted_out.stderr)


if __name__ == "__main__":
    unittest.main()
