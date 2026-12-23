#!/usr/bin/env python3
"""Installs the published Tauri CLI into Cargo's bin folder. Compiling it took 8 minutes on macOS.

To move to a new version, change VERSION and take the digests from its release page on GitHub.
"""

from __future__ import annotations

import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

VERSION = "2.13.1"
BUILDS = {
    ("darwin", "arm64"): (
        "cargo-tauri-aarch64-apple-darwin.zip",
        "226c0e0983c7f94df459997f673a8a118c63771b0175f6acf5a21b9307f2f468",
    ),
    ("win32", "amd64"): (
        "cargo-tauri-x86_64-pc-windows-msvc.zip",
        "b4ecddd30c3150e0c9ca829a2b65d8c56e03adfb94bb9bb2437cafb2c0b32f3c",
    ),
    ("linux", "x86_64"): (
        "cargo-tauri-x86_64-unknown-linux-gnu.tgz",
        "a7ce5f42f83c7c6d943b64497969a36d496ca7a10f5be1c4e231e4c29684a245",
    ),
}


def main() -> int:
    name, digest = BUILDS[(sys.platform, platform.machine().lower())]
    url = f"https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v{VERSION}/{name}"
    home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    with tempfile.TemporaryDirectory() as raw:
        archive = Path(raw) / name
        subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", str(archive), url], check=True)
        actual = hashlib.sha256(archive.read_bytes()).hexdigest()
        if actual != digest:
            print(f"error: checksum mismatch for {url}: {actual}", file=sys.stderr)
            return 1
        shutil.unpack_archive(str(archive), raw)
        program = "cargo-tauri.exe" if sys.platform == "win32" else "cargo-tauri"
        found = next(Path(raw).rglob(program))
        target = home / "bin" / program
        target.parent.mkdir(parents=True, exist_ok=True)
        # A new file, not an overwrite: macOS kills a program whose file changed in place.
        target.unlink(missing_ok=True)
        shutil.copy2(found, target)
        target.chmod(0o755)
    subprocess.run([str(target), "--version"], check=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
