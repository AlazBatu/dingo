#!/usr/bin/env python3
"""Checks on Linux that a page in the desktop app hears the microphone.

The web view has no microphone until the app turns it on, and hears nothing without the right
GStreamer plugins, so this starts the packaged app itself. The app opens a page of this script in
place of Dingo's. The page records as `index.html` does, with the real `mic.js`, and reports what
it heard. The microphone is a 440 Hz tone from a PulseAudio of its own, which hands over two seconds
of sound at once unless the app asks for less. Lost sound makes the tone too low. The window is on a
screen that nobody sees. Needs `xvfb`, `xauth` and `pulseaudio`:

    python3 scripts/ci/probe_microphone.py /usr/bin/dingo-desktop
    python3 scripts/ci/probe_microphone.py Dingo_0.2.0_amd64.AppImage
"""

from __future__ import annotations

import json
import os
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

TONE = 440
SECONDS = 5
MIC_JS = Path(__file__).resolve().parents[2] / "crates/dingo-cli/src/web/mic.js"
PAGE = """<!doctype html><title>Microphone</title><script>
(async () => {
  const said = { webrtc: 'RTCPeerConnection' in window };
  try {
    const stream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1 } });
    const ctx = new AudioContext();
    await ctx.audioWorklet.addModule('/mic.js');
    const node = new AudioWorkletNode(ctx, 'dingo-microphone');
    let count = 0, peak = 0, rises = 0, last = 0;
    setTimeout(finish, 20000);
    node.port.onmessage = (event) => {
      for (const sample of event.data) {
        // The tone may take a moment to begin.
        if (!count && Math.abs(sample) < 0.05) continue;
        if (last < 0 && sample >= 0) rises++;
        last = sample;
        peak = Math.max(peak, Math.abs(sample));
        count++;
      }
      if (count >= ctx.sampleRate * SECONDS) finish();
    };
    function finish() {
      if ('peak' in said) return;
      Object.assign(said, { peak, tone: count && rises / (count / ctx.sampleRate) });
      send();
    }
    ctx.createMediaStreamSource(stream).connect(node);
    node.connect(ctx.destination);
    await ctx.resume();
  } catch (error) { said.error = String(error); send(); }
  function send() { fetch('/heard', { method: 'POST', body: JSON.stringify(said) }); }
})();
</script>""".replace("SECONDS", str(SECONDS))


def problems(said: dict | None) -> list[str]:
    if said is None:
        return ["the page reported nothing"]
    found = []
    if said.get("error"):
        found.append(f"no microphone in the page: {said['error']}")
    elif said["peak"] < 0.05:
        found.append(f"the page heard silence (peak {said['peak']:.3f})")
    elif abs(said["tone"] - TONE) > TONE / 20:
        found.append(f"the page heard {said['tone']:.0f} Hz instead of {TONE} Hz, so sound is lost or changed")
    if said.get("webrtc"):
        found.append("WebRTC is on, which Dingo does not use")
    return found


def serve(answers: queue.Queue) -> ThreadingHTTPServer:
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            script = self.path == "/mic.js"
            body = MIC_JS.read_bytes() if script else PAGE.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/javascript" if script else "text/html")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self) -> None:
            answers.put(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(204)
            self.end_headers()

        def log_message(self, *_: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def hear(app: Path) -> dict | None:
    answers: queue.Queue = queue.Queue()
    server = serve(answers)
    with tempfile.TemporaryDirectory(prefix="dingo-mic-", ignore_cleanup_errors=True) as raw:
        env = {key: value for key, value in os.environ.items() if not key.startswith(("PULSE_", "WAYLAND_"))}
        env.update(
            HOME=raw,
            XDG_RUNTIME_DIR=raw,
            DINGO_WEB_URL=f"http://127.0.0.1:{server.server_port}/",
            # An AppImage otherwise needs FUSE.
            APPIMAGE_EXTRACT_AND_RUN="1",
        )
        programs = [
            ["pulseaudio", "-n", "--daemonize=no", "--exit-idle-time=-1", "-L", "module-native-protocol-unix",
             "-L", "module-null-sink", "-L", f"module-sine-source source_name=tone frequency={TONE}"],
            ["xvfb-run", "-a", str(app)],
        ]
        running = []
        try:
            for command in programs:
                running.append(subprocess.Popen(command, env=env, start_new_session=True))
                time.sleep(2)
            return answers.get(timeout=90)
        except queue.Empty:
            return None
        finally:
            server.shutdown()
            for process in reversed(running):
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                    process.wait(timeout=10)
                except ProcessLookupError:
                    pass
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)


def main() -> int:
    if len(sys.argv) != 2 or not sys.platform.startswith("linux"):
        print(__doc__)
        return 2
    said = hear(Path(sys.argv[1]).resolve())
    print(f"heard: {said}")
    found = problems(said)
    for problem in found:
        print(f"FAIL  {problem}")
    if not found:
        print("ok    the page hears the microphone")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
