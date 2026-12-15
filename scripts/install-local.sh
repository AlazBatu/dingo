#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="${DINGO_INSTALL_BIN:-$HOME/.cargo/bin/dingo}"
dest_dir="$(dirname "$dest")"

cd "$repo_root"
cargo build --release -p dingo-cli

mkdir -p "$dest_dir"
tmp="$(mktemp "${dest}.new.XXXXXX")"
trap 'rm -f "$tmp"' EXIT

# Atomic replace creates a fresh inode so Apple Silicon macOS never serves
# a stale vnode code-signing (CDHash) cache entry and SIGKILLs (exit 137).
cp "$repo_root/target/release/dingo" "$tmp"
chmod 755 "$tmp"
mv -f "$tmp" "$dest"
trap - EXIT

"$dest" --version
