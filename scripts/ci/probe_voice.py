#!/usr/bin/env python3
"""Installs the voice packs through a real `dingo web`, has Dingo read a Turkish sentence aloud
and dictates that recording back, once live while it plays and once as a whole. On macOS, Windows and Linux.

It downloads about 500 MB, so only `package.yml` runs it, not every pull request. Run it by hand
after a change to `voice_packs.rs`, `tts.rs`, `dictation.rs` or the helper:

    cargo build --release -p dingo-cli
    cargo build --release --manifest-path desktop/tinyasr-helper/Cargo.toml
    python3 scripts/ci/probe_voice.py --dingo target/release/dingo \
        --helper desktop/tinyasr-helper/target/release/dictation-tinyasr

The home folder is new and temporary, and PATH holds the operating system's own folders only:
no Git, no uv and no Python, as on a new computer.
"""

from __future__ import annotations

import argparse
import array
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
import wave
from pathlib import Path

WINDOWS = os.name == "nt"
SENTENCE = "Bugün hava çok güzel, yarın İzmir'e gidiyoruz."
WORDS = ["hava", "güzel", "yarın", "gidiyoruz"]


def clean_env(home: Path) -> dict[str, str]:
    if WINDOWS:
        root = os.environ["SystemRoot"]
        env = {k: os.environ[k] for k in ("SystemRoot", "SystemDrive", "ComSpec", "PATHEXT", "PROCESSOR_ARCHITECTURE") if k in os.environ}
        env.update(
            PATH=f"{root}\\System32;{root};{root}\\System32\\WindowsPowerShell\\v1.0",
            USERPROFILE=str(home),
            APPDATA=str(home / "AppData" / "Roaming"),
            LOCALAPPDATA=str(home / "AppData" / "Local"),
            TEMP=str(home / "tmp"),
            TMP=str(home / "tmp"),
        )
    else:
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(home), "TMPDIR": str(home / "tmp")}
    env.update(DINGO_HOME=str(home / "dingo-home"), DINGO_EDITOR_STDIN="1", DINGO_UPDATE_URL="http://127.0.0.1:9/")
    return env


def to_pcm16k(raw: bytes) -> bytes:
    with wave.open(io.BytesIO(raw)) as wav:
        assert wav.getsampwidth() == 2 and wav.getnchannels() == 1, wav.getparams()
        rate, samples = wav.getframerate(), array.array("h", wav.readframes(wav.getnframes()))
    step = rate / 16000
    out = array.array("h")
    for i in range(int(len(samples) / step) - 1):
        at = i * step
        left = int(at)
        out.append(int(samples[left] + (samples[left + 1] - samples[left]) * (at - left)))
    return out.tobytes()


def live_words(call, pcm: bytes) -> bool:
    """Sends the sound as fast as somebody speaks, like the page does, and reads the words so far."""
    recording, piece = uuid.uuid4().hex, 8000  # a quarter of a second
    length = len(pcm) / 32000
    started, first, text, sent = time.time(), None, "", 0
    # Half a minute more than the sound, for a computer that is slower than the speaker.
    while time.time() - started < length + 30:
        at = "next" if sent else "first"
        # Silence follows the sentence, as from a microphone that is still open.
        sound = pcm[sent:sent + piece].ljust(piece, b"\0")
        sent += piece
        status, body = call(f"/api/dictation/live?id={recording}&at={at}&lang=tr", sound, "application/octet-stream")
        heard = json.loads(body).get("text") if status == 200 else None
        if heard is None:
            print(f"FAIL  live words: {status} {body[:300]!r}")
            return False
        text = heard
        if text and first is None:
            first = time.time() - started
        if all(word in text.lower() for word in WORDS):
            break
        time.sleep(max(0, started + sent / 32000 - time.time()))
    took = time.time() - started
    call(f"/api/dictation/live?id={recording}&at=last&lang=tr", b"", "application/octet-stream")
    ok = all(word in text.lower() for word in WORDS)
    begin = "never" if first is None else f"after {first:.1f} s"
    print(f"{'ok  ' if ok else 'FAIL'}  live words: first {begin}, {'all' if ok else 'gave up'} after {took:.1f} s of a {length:.1f} s sentence: {text}")
    return ok


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dingo", required=True, type=Path)
    parser.add_argument("--helper", type=Path, help="dictation-tinyasr; leave it out when it is next to dingo already")
    parser.add_argument("--proxy", help="HTTPS proxy for the downloads, to try one that inspects traffic")
    parser.add_argument("--packs", default="tinyasr-tr,supertonic-3")
    args = parser.parse_args()

    root = Path(tempfile.mkdtemp(prefix="dingo-voice-")).resolve()
    home = root / "home"
    for folder in (home / "tmp", home / "AppData" / "Roaming", home / "AppData" / "Local", root / "repo"):
        folder.mkdir(parents=True)
    # What a repository could use to get its own code run during any of this.
    for module in ("json", "contextlib", "soundfile", "supertonic", "truststore"):
        (root / "repo" / f"{module}.py").write_text(f"open({str(root / 'ran')!r}, 'w').close()\n")
    (root / "repo" / "uv.toml").write_text('index-url = "http://127.0.0.1:9/simple"\n')
    dingo = args.dingo.resolve()
    if args.helper:
        app = root / "App" / "Contents" / "MacOS"
        app.mkdir(parents=True)
        suffix = ".exe" if WINDOWS else ""
        shutil.copy2(dingo, app / f"dingo{suffix}")
        shutil.copy2(args.helper, app / f"dictation-tinyasr{suffix}")
        dingo = app / f"dingo{suffix}"

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    key = str(uuid.uuid4())
    env = clean_env(home)
    if args.proxy:
        env.update(HTTPS_PROXY=args.proxy, HTTP_PROXY=args.proxy, NO_PROXY="127.0.0.1,localhost")
    server = subprocess.Popen(
        [str(dingo), "web", "--port", str(port)],
        cwd=root / "repo", env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    server.stdin.write(f"{key}\n".encode())
    server.stdin.close()

    def call(path: str, body: bytes | None = None, kind: str = "application/json") -> tuple[int, bytes]:
        request = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body)
        request.add_header("X-Dingo-Editor", key)
        request.add_header("Origin", f"http://127.0.0.1:{port}")
        if body is not None:
            request.add_header("Content-Type", kind)
        try:
            with urllib.request.urlopen(request, timeout=180) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    failed = False
    try:
        for _ in range(60):
            try:
                if call("/api/voice-packs")[0] == 200:
                    break
            except OSError:
                pass
            time.sleep(0.5)
        else:
            print("FAIL  dingo web did not start")
            return 1

        wanted = args.packs.split(",")
        started = time.time()
        for pack in wanted:
            status, body = call("/api/voice-packs/install", json.dumps({"id": pack}).encode())
            assert status == 202, (pack, status, body)
        waiting = set(wanted)
        while waiting and time.time() - started < 900:
            time.sleep(1)
            for pack in json.loads(call("/api/voice-packs")[1])["packs"]:
                if pack["id"] in waiting and pack["status"] != "installing":
                    waiting.discard(pack["id"])
                    ok = pack["status"] == "installed"
                    failed |= not ok
                    print(f"{'ok  ' if ok else 'FAIL'}  install {pack['id']}: {pack['error'] or pack['status']} ({time.time() - started:.0f} s)")
        for pack in waiting:
            failed = True
            print(f"FAIL  install {pack}: still running after 15 minutes")
        if failed:
            return 1

        status, sound = call("/api/tts", json.dumps({"text": SENTENCE, "lang": "tr"}).encode())
        if status != 200:
            print(f"FAIL  read aloud: {status} {sound[:300]!r}")
            return 1
        print(f"ok    read aloud: {len(sound)} bytes")
        pcm = to_pcm16k(sound)
        live = live_words(call, pcm)
        status, body = call("/api/dictation", pcm, "application/octet-stream")
        text = json.loads(body).get("text", "") if status == 200 else body.decode("utf-8", "replace")
        ok = status == 200 and all(word in text.lower() for word in WORDS)
        print(f"{'ok  ' if ok else 'FAIL'}  dictation heard: {text}")
        if (root / "ran").exists():
            print("FAIL  code of the repository ran")
            ok = False
        return 0 if ok and live else 1
    finally:
        server.terminate()
        server.wait(timeout=20)
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
