# Dingo Desktop

Tauri v2 desktop shell for Dingo. It wraps the existing embedded Web UI in a
native window: the app reserves a free loopback port, starts
`dingo web --port <port>`, waits until the server accepts connections, and then
navigates the window to `http://127.0.0.1:<port>/`. Closing the app terminates
the child `dingo web` process (and its process group on Unix).

The desktop crate is a separate Cargo workspace (`desktop/Cargo.toml`), excluded
from the root workspace, so `cargo test --workspace` and the default CI job do
not pull Tauri or system webview dependencies.

## Requirements

- Rust 1.92+ (Tauri v2)
- The `dingo` binary. Place it next to the desktop executable, on `PATH`, or set
  `DINGO_BIN=/path/to/dingo`.
- macOS: Xcode Command Line Tools. Windows: WebView2 runtime. Linux: GTK 3 and
  WebKitGTK packages required by Tauri v2 (same as any Tauri app).

## Run in development

```sh
cargo run --manifest-path desktop/Cargo.toml
```

Environment variables:

| Variable | Effect |
|---|---|
| `DINGO_BIN` | Explicit path to the `dingo` binary. |
| `DINGO_WEB_URL` | Skip starting `dingo web` and open this URL directly. |

The loading screen polls the `startup_status` Tauri command. If `dingo` cannot
be found or the server does not become ready within 10 seconds, the screen
shows the error, a Retry button (`retry_start`) and a technical details toggle.

## Package

```sh
cargo build --release --manifest-path desktop/Cargo.toml
```

To produce platform bundles (`.app`/`.dmg`, `.msi`/NSIS, `.deb`/AppImage)
install the Tauri CLI and run:

```sh
cargo install tauri-cli --version "^2"
cd desktop && cargo tauri build
```

Copy the `dingo` binary next to the bundled executable before distribution, or
ship it as a sidecar in a later change.

## Platform notes

- **macOS:** unsigned development builds open locally. Distribution needs code
  signing and notarization (not configured yet).
- **Windows:** requires WebView2; `dingo.exe` must be next to the app binary or
  on `PATH`.
- **Linux:** build host needs WebKitGTK/GTK 3 development headers.

## Verification

```sh
cargo fmt --manifest-path desktop/Cargo.toml -- --check
cargo test --manifest-path desktop/Cargo.toml
cargo check --manifest-path desktop/Cargo.toml
```

CI runs `cargo check --manifest-path desktop/Cargo.toml` on macOS only.

## Known limits

- No code signing, notarization or auto-update yet.
- The window loads the embedded Web UI in a default Tauri webview; native
  menu, tray icon and deep links are not implemented.
- `dingo web` binds `127.0.0.1` only. The desktop shell does not expose it on
  the network.
- Installers/release downloads are not published yet; no Hostinger deployment or
  download link is set up.
