# Dingo Agent Instructions

## Desktop Only, No Phones

Dingo is a desktop app for macOS, Windows and Linux. **The smallest window is 900 × 600** (`minWidth` and `minHeight` in `desktop/tauri.conf.json`).

- Do not design, build, test, screenshot or review anything narrower than 900. No 320, 375, 390 or 768, no phone or tablet view, no touch layout.
- Look at a screen at two widths: 1360 and 900.
- Do not report a problem that shows only below 900. Old styles for narrow windows may stay where they are; do not extend them.
- The website in `website/` is the exception: people do open it on a phone.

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

## Releases

Follow `.claude/skills/release/SKILL.md` for every release: it lists what has to change (version, README, pictures, site, GitHub page) and in which order. `python3 scripts/release.py check` fails when a place names another version.

## Interface Work

`DESIGN.md` is the quality standard for every screen. Read it before you touch the UI, and work to it, not to the code that happens to be there.

- **Scout** starts from the person, not the markup: what they came to do, what they would not understand, what could be removed. If the feature behind a screen makes no sense, say so and propose a better one.
- **Hunter** builds only from the existing tokens and parts. A new color, size, control height or component means changing `DESIGN.md` first.
- **Watchdog** opens the real screen with real data, in both themes and at 1360 and 900 wide, and goes through "Before you call a screen done". Reading the diff is not a design review. Reject work that passes the tests but fails the checklist.

`cargo test -p dingo-cli --test design_contract` rejects literal colors, off-scale sizes, extra control heights, typed icons and unreadable contrast.
