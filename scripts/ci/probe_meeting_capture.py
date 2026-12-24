#!/usr/bin/env python3
"""Runs the meeting recorder for Windows (`desktop/meeting-capture-win`) the way Dingo does.

GitHub's Windows machines have no sound device. There it checks that the recorder says so with
exit code 5 instead of hanging or pretending to record. On a computer with a microphone and
speakers it records both for three seconds, stops by closing stdin and checks the length:

    cargo build --manifest-path desktop/meeting-capture-win/Cargo.toml
    python scripts/ci/probe_meeting_capture.py desktop/meeting-capture-win/target/debug/meeting-capture.exe
"""

from __future__ import annotations

import subprocess
import sys
import time
from pathlib import Path

NO_DEVICE = 5
BAD_ARGUMENTS = 4
MEANING = {0: "recorded", NO_DEVICE: "no device", 6: "Windows denied the microphone"}
SECONDS = 3
BYTES_PER_SECOND = 16_000 * 2


def exit_code(helper: Path, *args: str) -> int:
    return subprocess.run([str(helper), *args], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, timeout=30).returncode


def record(helper: Path, mode: str) -> tuple[int, int]:
    """The exit code and how many bytes arrived. Stdin stays open while it records."""
    process = subprocess.Popen([str(helper), "--mode", mode], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    deadline = time.monotonic() + SECONDS
    while process.poll() is None and time.monotonic() < deadline:
        time.sleep(0.05)
    # Closes stdin, which is how Dingo stops it, and reads what is left.
    sound, _ = process.communicate(timeout=15)
    return process.returncode, len(sound)


def problems(check: int, bad_arguments: int, recordings: dict[str, tuple[int, int]]) -> list[str]:
    found = []
    if bad_arguments != BAD_ARGUMENTS:
        found.append(f"unknown mode: expected exit code {BAD_ARGUMENTS}, got {bad_arguments}")
    if check not in (0, NO_DEVICE):
        found.append(f"--check: expected 0 or {NO_DEVICE}, got {check}")
    for mode, (code, size) in recordings.items():
        if code not in MEANING:
            found.append(f"{mode}: unexpected exit code {code}")
        if code == 0:
            seconds = size / BYTES_PER_SECOND
            # A slow device may need a moment, but silence has to be written as well.
            if not SECONDS - 1 <= seconds <= SECONDS + 1 or size % 2:
                found.append(f"{mode}: {seconds:.2f} seconds of sound in {SECONDS} seconds")
    worked = any(code != NO_DEVICE for code, _ in recordings.values())
    if check == NO_DEVICE and worked:
        found.append("--check found no device, but one could be opened")
    return found


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    helper = Path(sys.argv[1]).resolve()
    check = exit_code(helper, "--check")
    bad_arguments = exit_code(helper, "--mode", "none")
    recordings = {mode: record(helper, mode) for mode in ("mic", "system")}
    print(f"--check: {check}")
    for mode, (code, size) in recordings.items():
        print(f"{mode}: exit code {code} ({MEANING.get(code, 'unknown')}), {size / BYTES_PER_SECOND:.2f} seconds of sound")
    found = problems(check, bad_arguments, recordings)
    for problem in found:
        print(f"FAIL  {problem}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
