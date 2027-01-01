# Dingo Desktop

Tauri v2 native shell for Dingo. It opens the existing embedded Web UI in a
native window, starts the bundled `dingo` CLI as a sidecar (`dingo web --port
<port>`), waits until the sidecar reports that it owns the port, then navigates to it. Closing the app
terminates the child process tree.

Packaged users do not need `dingo` on `PATH` and do not need to set `DINGO_BIN`:
the app ships the CLI for its own target triple and resolves it next to its own
executable. The startup screen follows the system appearance, shows actionable
errors in English, supports Retry, copies diagnostics, and exposes server output
under **Technical details**.

## Requirements

- Rust 1.92+ (Tauri v2)
- Tauri CLI v2 for packaging (`cargo tauri build`). The desktop crate is a
  separate Cargo workspace, excluded from the root workspace, so normal
  `cargo test --workspace` does not pull Tauri or system webview dependencies.
- macOS: Xcode Command Line Tools. Windows: WebView2 runtime (the NSIS config
  uses the WebView2 bootstrapper when missing). Linux: GTK 3, WebKitGTK 4.1,
  `librsvg2-dev`, `patchelf`/`libfuse2` for AppImage, plus Tauri's standard
  Debian build dependencies.

## Runtime behaviour

### Bundled CLI resolution

Resolution order is deterministic and never trusts the current directory:

1. `DINGO_BIN` — explicit development override. Relative or invalid paths fail
   with a clear message instead of silently falling back.
2. The sidecar next to the running executable (`Contents/MacOS/dingo` in a
   macOS `.app`, `dingo` next to the binary on Linux, `dingo.exe` on Windows).
   `tauri-build` copies it next to `desktop/target/<profile>/dingo-desktop` for
   development too.
3. `PATH` — development fallback only.

A development placeholder left by a debug build is skipped in favour of a real
binary and produces an explicit message if no real CLI exists.

### Web server port

The shell starts `dingo web` on a stable loopback port so the webview origin
(`http://127.0.0.1:<port>`) stays the same across launches and browser storage
(theme, accent, queue draft, prompt history, notification prefs) persists. It
probes `7878..7893` (starting at the `dingo web` default) sequentially and only
falls back to an OS-assigned ephemeral port if the whole range is busy. A busy
port is skipped; if another Dingo instance already owns `7878`, the new window
uses the next free port and therefore a separate storage origin.

Every web API request needs an access key. The shell creates one per start,
sends it to the sidecar on stdin (`DINGO_EDITOR_STDIN=desktop`) and puts it in the URL
fragment only after the sidecar prints `listening on http://127.0.0.1:<port>/`.
Reload in the web UI restarts the same bundled binary with the same key and
keeps the port open meanwhile. On Windows it is not offered; restart the app.

### Clean GUI launch environment

Apps opened from Finder/Launchpad do not inherit a terminal environment. The
shell therefore:

- launches `dingo web` with working directory set to the user's home directory
  (falling back to the executable directory), never `/`;
- augments `PATH` with the executable directory, Homebrew (`/opt/homebrew/bin`,
  `/usr/local/bin`, `/opt/local/bin`), Linux local paths, `~/.cargo/bin`,
  `~/.local/bin`, `~/.volta/bin`, `~/.bun/bin`, nvm/fnm Node bin directories,
  and on Windows `%APPDATA%\npm`, Git install directories, Scoop and Chocolatey
  shims; existing entries are kept and duplicates removed;
- discovers `git` in that enriched `PATH` for diagnostics;
- captures bounded stdout/stderr from `dingo web` (also shown in the error
  screen);
- spawns the sidecar without a console window on Windows
  (`CREATE_NO_WINDOW` plus the GUI subsystem) and terminates the process group
  on Unix / process tree on Windows when the app exits.

Diagnostics include app version/OS/architecture, resolved CLI path and source,
server URL, working directory, discovered `git`, the effective `PATH`, and the
server output tail.

### Environment variables (development)

| Variable | Effect |
|---|---|
| `DINGO_BIN` | Explicit path to a development `dingo` binary. |
| `DINGO_WEB_URL` | Skip starting `dingo web` and open this URL directly (http/https only). Use the private link that `dingo web` prints; the bare address has no key. |

### Startup and retry UI

`desktop/dist/index.html` is embedded in the binary. It shows a lightweight
native-style startup surface (system light/dark appearance, reduced-motion and
increased-contrast support), polls `startup_status`, and on failure shows the
message, a concrete next step, **Retry** (`retry_start`), **Copy
diagnostics**, and a collapsible technical details pane. Keyboard focus moves to
Retry when an error appears; all controls have visible focus rings.

## Run in development

```sh
cargo run --manifest-path desktop/Cargo.toml
```

In a clean checkout `cargo check`, `cargo test`, and debug builds stage a tiny
placeholder sidecar so they work before the CLI is compiled. To run the debug
app without `DINGO_BIN`/`PATH` setup, stage the real sidecar first:

```sh
cargo run --manifest-path desktop/scripts/prepare-sidecar/Cargo.toml
cargo run --manifest-path desktop/Cargo.toml
```

The helper builds the root `dingo-cli` in release mode for the current target
triple, copies it to `desktop/binaries/dingo-<target-triple>[.exe]`, and removes
stale sidecars for other triples. `cargo tauri build` runs the same helper
automatically through `beforeBuildCommand` (Tauri executes hooks from the
repository root, hence the `desktop/...` manifest path), using Tauri's
`TAURI_ENV_TARGET_TRIPLE` so cross/`--target` builds stage the matching
architecture.

## Package

Build and install the desktop app from the repository root with one command
(`--undo` / `-Undo` restores the previous one; on Windows a released version comes
back with its command line tool):

```sh
./scripts/install-local.sh --app  # macOS and Linux
.\scripts\install-local.ps1 -App  # Windows (PowerShell)
```

To build packages without installing them, run `cargo tauri build` from `desktop/`:

`beforeBuildCommand` runs `cargo run --quiet --manifest-path
desktop/scripts/prepare-sidecar/Cargo.toml` first; it builds `dingo-cli` for the target
triple (in the repository `target/` directory, independent of the parent
`CARGO_TARGET_DIR`) and stages `binaries/dingo-<target-triple>[.exe]`. The
Tauri bundler then embeds it as the `dingo` sidecar. If the CLI build fails or
no sidecar exists, the build fails rather than bundling a stale binary.

Platform config files are merged automatically by Tauri:

| Platform | Config | Targets | Output under the desktop target dir |
|---|---|---|---|
| macOS | `tauri.macos.conf.json` | `app`, `dmg` | `release/bundle/macos/Dingo.app`, `release/bundle/dmg/Dingo_<version>_<arch>.dmg` |
| Windows | `tauri.windows.conf.json` | `nsis` (current-user install, English/Turkish) | `release/bundle/nsis/Dingo_<version>_x64-setup.exe` |
| Linux | `tauri.linux.conf.json` | `deb`, `appimage` | `release/bundle/deb/*.deb`, `release/bundle/appimage/*.AppImage` |

Build each target triple separately (`cargo tauri build --target <triple>`).
Universal macOS sidecars (`universal-apple-darwin`) are intentionally rejected
by the helper with a clear error; build per architecture instead.

Development macOS bundles are signed ad hoc (`signingIdentity: "-"`), without a
certificate. This binds the bundle ID to the app, so macOS privacy settings list
one Dingo instead of two. Each new build is still a new app to macOS and can need
its permissions again; only a Developer ID certificate avoids that.
`APPLE_SIGNING_IDENTITY` replaces the ad hoc identity. Signing turns on the
hardened runtime, which blocks the microphone without `Entitlements.plist`.

## Icons

`desktop/icons/` contains the logo, Alpha on a bright tile (`dingo.svg`, and
`dingo-small.svg` for 24 px and below), rendered to the PNG sizes used by Tauri, `icon.icns` (16–1024 px),
`icon.ico` (16–256 px) and Windows Store tile logos. Regenerate with:

```sh
python3 desktop/scripts/generate_icons.py
```

Requires Pillow, Playwright with Chromium, and macOS (`iconutil`).

## Verification

```sh
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo fmt --manifest-path desktop/scripts/prepare-sidecar/Cargo.toml -- --check
cargo check --manifest-path desktop/Cargo.toml
cargo test --manifest-path desktop/Cargo.toml
cargo test --manifest-path desktop/scripts/prepare-sidecar/Cargo.toml
cargo test --manifest-path desktop/meeting-capture-win/Cargo.toml
```

## Current limits

- No Developer ID signing, notarization or auto-update yet. macOS bundles are signed ad hoc.
- The Linux packages are built and smoke-tested in CI, but nobody has used the
  app on a real Linux computer yet.
- The Linux packages have dictation, but no recording of meetings, and Dingo does
  not turn off the sound of the computer while you dictate.
- The Windows recorder (`meeting-capture-win`) hears what the default output
  device plays. A call on another device is not recorded.
- The web UI itself lives in `crates/dingo-cli/src/web/index.html` and is
  maintained separately; this crate only ships the startup/retry surface.
- Native menu extras, tray icon, deep links and protocol handlers are not
  implemented.
- `dingo web` binds loopback only; the desktop shell never exposes it on the
  network.
