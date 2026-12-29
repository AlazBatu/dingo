# CI and packaging workflows

## `ci.yml` (automatic on `push` to `main` and `pull_request`)

Read-only permissions (`contents: read`). No signing secrets are referenced or
available to pull requests.

| Job | Runs on | What it proves |
|---|---|---|
| `check` | `ubuntu-latest`, `macos-latest`, `windows-latest` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, then native smoke tests. |
| `desktop` | `ubuntu-latest`, `macos-latest`, `windows-latest` | Desktop crate formatting, `cargo clippy --manifest-path desktop/Cargo.toml --all-targets --locked -- -D warnings`, `cargo check --manifest-path desktop/Cargo.toml --locked`, `cargo test --manifest-path desktop/Cargo.toml --locked`. Linux installs WebKitGTK/GTK Tauri system dependencies first. |
| `web-ux` | WebKit on `macos-latest` and `ubuntu-latest`, Chromium on `ubuntu-latest` | `scripts/ci/check_web_ui.py` (rejects `innerHTML`) and the Playwright UX regression `crates/dingo-cli/tests/workspace.py`. WebKit stands for the app on macOS and Linux, Chromium for the app on Windows. |
| `ci-config` | `ubuntu-latest` | Parses both workflows, checks CI invariants (matrix coverage, locked commands, secret gating, no publishing) and tests the helper scripts in `scripts/ci/test_ci_helpers.py`. |

### Native smoke tests

`scripts/ci/smoke.py` is standard-library Python and runs natively on each OS
with no shell dependency. It uses temporary `DINGO_HOME` directories, loopback
ports, and a closed loopback update URL so nothing touches the network.

- `cli`: `--help`, `--version`, `version --json`, `status --json`, `doctor --json`.
- `daemon`: starts `dingo serve`, waits for `doctor --json` to report the daemon
  as `ok`, and checks `state.db` exists.
- `web`: starts `dingo web --port <free>` and expects the embedded UI (`<title>Dingo</title>`) over HTTP 200.
- `sidecar`: copies the binary into a staged package layout next to a desktop
  host placeholder, removes `DINGO_BIN`, limits `PATH` to the package directory,
  and runs `version --json`, `status --json`, and `web`. The packaging workflow
  also passes `--package-root` to smoke the real sidecar extracted from the
  built `.app`, `.deb`, or `desktop/target/release`.
- `clean-install`: installs the binary into a fresh prefix, removes `DINGO_BIN`,
  limits `PATH` to that prefix, and runs the CLI plus the web server from an
  empty directory outside the repository.

Voice packs: `package.yml` also runs `scripts/ci/probe_voice.py` with the packaged app on
every system. It installs a language and read aloud with only the folders of the operating system
on `PATH`, reads a sentence aloud and dictates it back.

Microphone on Linux: `package.yml` runs `scripts/ci/probe_microphone.py` with the packaged app from
the `.deb` and with the AppImage. The app opens a test page on a virtual screen, and the page has to
hear a tone from a virtual microphone.

Local helper checks (host):

```sh
python3 scripts/ci/check_web_ui.py
python3 scripts/ci/test_ci_helpers.py
python3 scripts/ci/smoke.py --binary target/debug/dingo --suite all
```

## `package.yml` (manual `workflow_dispatch` only)

This workflow **never publishes** a release, tag, package registry entry, or
deployment. It only uploads workflow artifacts. `permissions: contents: read`.

Inputs:

- `sign_macos` (boolean, default `false`): require Developer ID signing and
  notarization on macOS.
- `sign_windows` (boolean, default `false`): require Authenticode signing on Windows.
- `artifact_label` (string, optional): suffix for artifact names
  (`[A-Za-z0-9][A-Za-z0-9._-]{0,31}`); does not change the app version.

### Prerequisites

- Root Rust workspace and the standalone desktop workspace (`desktop/Cargo.lock`
  is used with `--locked`).
- Rust stable >= 1.92 for Tauri v2.
- Tauri CLI v2 (the published build, pinned in `scripts/ci/install_tauri_cli.py`, installed by the workflow).
- Linux: `build-essential`, `curl`, `file`, `libayatana-appindicator3-dev`,
  `librsvg2-dev`, `libssl-dev`, `libwebkit2gtk-4.1-dev`, `libxdo-dev`,
  `patchelf`, `wget`, and `pulseaudio`, `xauth`, `xvfb` for the microphone check
  (installed by the workflow).
- macOS: Xcode Command Line Tools; `codesign`, `xcrun stapler`, `spctl`, `hdiutil`.
- Windows: MSVC toolchain, WebView2 runtime, NSIS/signtool support used by Tauri.
- Tauri's `externalBin` sidecar setup lives in `desktop/` (owned by the desktop
  build); this workflow invokes `cargo tauri build` from `desktop/` and does not
  duplicate that wiring.

### Outputs (workflow artifacts, 14-day retention)

Each platform job collects and uploads:

- CLI archive (always unsigned): `dingo-cli-<version>[-<label>]-<platform>-<arch>-unsigned.tar.gz`
  for macOS/Linux, `.zip` for Windows.
- Desktop bundles with an explicit signing state in the filename:
  - macOS: `dingo-desktop-...-<signed|unsigned>.dmg`
  - Windows: `dingo-desktop-...-<signed|unsigned>.exe` (NSIS)
  - Linux: `dingo-desktop-...-unsigned.deb` and `-unsigned.AppImage`
- `BUILD-METADATA-<platform>.json` with `desktop_signed`,
  `desktop_signing_verified`, and `cli_archive_signed: false`.
- `SHA256SUMS-<platform>.txt`.

The `collect` job downloads all platform artifacts, verifies each per-platform
checksum manifest, writes `SIGNING-STATUS.txt` (explicitly marking unsigned
artifacts), writes combined `SHA256SUMS.txt`, verifies it, and uploads
`dingo-packages-all`.

Verify checksums locally:

```sh
sha256sum -c SHA256SUMS.txt           # Linux
shasum -a 256 -c SHA256SUMS.txt       # macOS
python3 scripts/ci/package_artifacts.py verify --manifest SHA256SUMS.txt  # any OS
```

Checksums prove integrity only; they are not signatures.

### Optional real signing and notarization (fail closed)

Requests only run when the matching input is `true`. The preflight
`require-signing` step rejects missing, empty, placeholder, or malformed (non-base64)
certificate values before building. Post-build verification fails the job if the
artifact is not actually signed/notarized, so unsigned output is never uploaded
as signed. Signing secrets are referenced only by gated steps in this
`workflow_dispatch` workflow, never by `ci.yml` or pull request triggers.

macOS (`sign_macos: true`) requires all of:

- `APPLE_CERTIFICATE`: base64-encoded Developer ID Application `.p12`
- `APPLE_CERTIFICATE_PASSWORD`
- `APPLE_SIGNING_IDENTITY`: e.g. `Developer ID Application: Name (TEAMID)`
- `APPLE_ID`, `APPLE_PASSWORD` (app-specific password), `APPLE_TEAM_ID`

Tauri signs and notarizes the app/DMG. The workflow then runs
`codesign --verify --deep --strict`, rejects `Signature=adhoc`, checks for
`Authority=Developer ID Application`, `xcrun stapler validate` on the app and
DMG, and `spctl --assess`.

Windows (`sign_windows: true`) requires all of:

- `WINDOWS_CERTIFICATE`: base64-encoded code-signing `.pfx` (with code-signing EKU)
- `WINDOWS_CERTIFICATE_PASSWORD`

The workflow imports the PFX into the ephemeral runner certificate store, passes
a generated Tauri config overlay (`certificateThumbprint`, SHA-256, timestamp URL)
to `cargo tauri build`, then verifies the installer with
`Get-AuthenticodeSignature` (status must be `Valid` with a signer certificate).
Temporary signing material is removed afterwards.

### What is not signed (by design / currently)

- Linux `.deb` and AppImage packages: **never signed** by this workflow.
- CLI archives: **always unsigned**, even on a signed desktop run.
- Runs with `sign_macos: false` / `sign_windows: false`: desktop bundles are
  **unsigned** and named `-unsigned`.
- No Tauri updater signing, SBOM, provenance attestation, or release publishing.
- A signed macOS run does not sign Windows/Linux outputs (and vice versa);
  each platform artifact states its own status in its filename and metadata.
