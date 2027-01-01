# Dingo Agent Instructions

## Desktop Only, No Phones

Dingo is a desktop app for macOS, Windows and Linux. **The smallest window is 900 × 600** (`minWidth` and `minHeight` in `desktop/tauri.conf.json`).

- Do not design, build, test, screenshot or review anything narrower than 900. No 320, 375, 390 or 768, no phone or tablet view, no touch layout.
- Look at a screen at two widths: 1360 and 900.
- Do not report a problem that shows only below 900. Old styles for narrow windows may stay where they are; do not extend them.
- The website in `website/` is the exception: people do open it on a phone.

## For Everybody, on Three Systems

Dingo is open source. The person who asks for a feature is one of its users, not the only one.

- A feature works on macOS, Windows and Linux. Name what it does on each before you write code.
- When a system cannot have it, say why in the report and add the missing part to the backlog. "I only have a Mac here" is a reason for not testing, not for leaving it out.
- The same holds for providers: a feature is Dingo's own and works with every CLI and API model, not with the one you tried.
- Texts say "this computer", not "this Mac", unless only a Mac can do it.

## What Goes to GitHub

The repository is public. It holds the product, and what somebody needs to build, test and change it.

- Reviews, reports, plans, drafts, measurements and the maintainer's own procedures go to `docs/`. Git ignores that folder.
- Roles and skills of one person stay with that person, not in `.dingo/` or `.claude/` of this repository.
- Everything in the repository is in English, commit messages too, whatever language the chat is in. The exceptions are words that the program has to recognize, and test data.

## Design Before Patch

Before you write code, compare the smallest patch with the design that makes the problem impossible. Keeping existing code is no reason by itself. When you choose the design, delete the old way in the same change. What is kept in two places becomes one first.

## Installing a Local Release Build (macOS Apple Silicon)

Never overwrite `~/.cargo/bin/dingo` in place with `cp target/release/dingo ~/.cargo/bin/dingo`.
On Apple Silicon macOS, an in-place `cp` reuses the old inode while the kernel keeps the previous CDHash in its vnode code-signing cache, causing subsequent launches to die immediately with `SIGKILL` (`exit 137`).

Always install local release builds with:

```bash
./scripts/install-local.sh        # CLI
./scripts/install-local.sh --app  # desktop app (--undo restores the previous one)
```

(Or `cargo install --path crates/dingo-cli` for the CLI.) Both CLI paths create a fresh inode and verify `$HOME/.cargo/bin/dingo --version`. On Windows, use `.\scripts\install-local.ps1` and `.\scripts\install-local.ps1 -App` (`-Undo` restores the previous one).

## Verification Before Finishing

- Rust changes: `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
- Web UI (`crates/dingo-cli/src/web/index.html`) changes: `python3 crates/dingo-cli/tests/workspace.py` (no `innerHTML` anywhere in `index.html`). It runs in WebKit, which shows the app on macOS and Linux, and in Chromium, which shows it on Windows. While you work, name an engine and words of a test: `workspace.py webkit chat_stays`.
- Svelte UI (`crates/dingo-cli/ui/`) changes: run `cd crates/dingo-cli/ui && npm run check && npm run build` and commit the updated `crates/dingo-cli/src/web/ui.js`.
- Tests stay unseen: no window on the screen, no focus taken, and no question to the user, such as for the microphone.

## Releases

The maintainer follows `docs/release.md` for every release: it lists what has to change (version, README, pictures, site, GitHub page) and in which order. Like all of `docs/` it is not published. `python3 scripts/release.py check` fails when a place names another version.

## Interface Work

`DESIGN.md` is the quality standard for every screen. Read it before you touch the UI, and work to it, not to the code that happens to be there.

- **Scout** starts from the person, not the markup: what they came to do, what they would not understand, what could be removed. If the feature behind a screen makes no sense, say so and propose a better one.
- **Hunter** builds only from the existing tokens and parts. A new color, size, control height or component means changing `DESIGN.md` first.
- **Watchdog** opens the real screen with real data, in both themes and at 1360 and 900 wide, and goes through "Before you call a screen done". Reading the diff is not a design review. Reject work that passes the tests but fails the checklist.

`cargo test -p dingo-cli --test design_contract` rejects literal colors, off-scale sizes, extra control heights, typed icons and unreadable contrast.
