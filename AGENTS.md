# Dingo Agent Instructions

## Installing a Local Release Build (macOS Apple Silicon)

Never overwrite `~/.cargo/bin/dingo` in place with `cp target/release/dingo ~/.cargo/bin/dingo`.
On Apple Silicon macOS, an in-place `cp` reuses the old inode while the kernel keeps the previous CDHash in its vnode code-signing cache, causing subsequent launches to die immediately with `SIGKILL` (`exit 137`).

Always install local release builds with:

```bash
./scripts/install-local.sh
```

(Or `cargo install --path crates/dingo-cli`.) Both create a fresh inode and verify `$HOME/.cargo/bin/dingo --version`.

## Verification Before Finishing

- Rust changes: `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
- Web UI (`crates/dingo-cli/src/web/index.html`) changes: `python3 crates/dingo-cli/tests/workspace.py` (no `innerHTML` anywhere in `index.html`).
