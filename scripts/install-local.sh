#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
die() { echo "error: $*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Usage: ./scripts/install-local.sh [--app | --undo | --help]
  (no option)  Build and install the dingo CLI atomically.
  --app        Build and install the desktop app, keeping the previous one.
  --undo       Swap the installed desktop app with the previous one.
  --help       Show this help.
Env: DINGO_INSTALL_BIN, DINGO_INSTALL_APP (.app or .AppImage).
EOF
}

resolve_app_target() {
    local os default_target
    os="$(uname -s)"
    case "$os" in
        Darwin) default_target="/Applications/Dingo.app" ;;
        Linux) default_target="$HOME/.local/bin/Dingo.AppImage" ;;
        *) die "Unsupported OS for desktop app install: $os" ;;
    esac
    target="${DINGO_INSTALL_APP:-$default_target}"
    while [[ "$target" == */ && "$target" != "/" ]]; do target="${target%/}"; done
    case "$target" in
        *.app) bundle="app"; ext=".app"; subdir="macos" ;;
        *.AppImage) bundle="appimage"; ext=".AppImage"; subdir="appimage" ;;
        *) die "DINGO_INSTALL_APP must end in .app or .AppImage: $target" ;;
    esac
    dest_dir="$(dirname "$target")"
    name="$(basename "$target")"
    new="$dest_dir/.${name}.new"
    prev="$dest_dir/.${name}.previous"
}

# The same target again: without it the command would undo another app.
undo_command() {
    printf '%s%q --undo' "${DINGO_INSTALL_APP:+DINGO_INSTALL_APP=$(printf '%q' "$target") }" "$0"
}

check_disk_space() {
    local dir="$1" free_kb
    while [[ ! -e "$dir" ]]; do dir="$(dirname "$dir")"; done
    free_kb="$(df -Pk "$dir" | awk 'NR==2 {print $4}')"
    [[ "$free_kb" =~ ^[0-9]+$ ]] || die "Could not check free disk space at $dir."
    if (( free_kb < 1048576 )); then
        die "Only $((free_kb / 1024)) MB free at $dir; at least 1 GB (1024 MB) is needed to build."
    fi
}

ensure_tauri_cli() {
    if ! cargo tauri --version >/dev/null 2>&1; then
        echo "cargo tauri not found; installing it with scripts/ci/install_tauri_cli.py..."
        python3 "$repo_root/scripts/ci/install_tauri_cli.py"
    fi
}

swap() {
    local target_path="$1" prev_path="$2" new_path="$3" had_prev=0
    # Without an app in place, a run was cut off here, and the previous one is all there is.
    if [[ -e "$target_path" || -L "$target_path" ]]; then
        rm -rf "$prev_path"
        mv "$target_path" "$prev_path"
        had_prev=1
    fi
    if ! mv "$new_path" "$target_path"; then
        (( had_prev == 1 )) && mv "$prev_path" "$target_path" || true
        die "Could not move $new_path to $target_path."
    fi
}

install_cli() {
    local dest="${DINGO_INSTALL_BIN:-$HOME/.cargo/bin/dingo}" tmp
    cd "$repo_root"
    cargo build --release -p dingo-cli
    mkdir -p "$(dirname "$dest")"
    tmp="$(mktemp "${dest}.new.XXXXXX")"
    trap 'rm -f "$tmp"' EXIT
    # Fresh inode avoids stale vnode code-signing (CDHash) cache SIGKILL (137) on Apple Silicon.
    cp "$repo_root/target/release/dingo" "$tmp"
    chmod 755 "$tmp"
    mv -f "$tmp" "$dest"
    trap - EXIT
    "$dest" --version
}

verify_mac_app() {
    local app="$1" ent
    codesign --verify --deep --strict "$app" >/dev/null 2>&1 || die "Code signature check failed for $app. Nothing was replaced."
    ent="$(codesign -d --entitlements - --xml "$app" 2>/dev/null)" || die "Could not read entitlements from $app."
    python3 -c '
import plistlib, sys
raw = sys.stdin.buffer.read()
idx = raw.find(b"<?xml")
data = plistlib.loads(raw[idx:] if idx >= 0 else raw)
sys.exit(0 if isinstance(data, dict) and data.get("com.apple.security.device.audio-input") is True else 1)
' <<< "$ent" 2>/dev/null || die "Built app is missing com.apple.security.device.audio-input=true entitlement. Nothing was replaced."
}

install_app() {
    resolve_app_target
    check_disk_space "$repo_root/desktop/target"
    ensure_tauri_cli

    local bundle_dir="$repo_root/desktop/target/release/bundle/$subdir"
    rm -rf "$bundle_dir"
    (cd "$repo_root/desktop" && cargo tauri build --bundles "$bundle")

    shopt -s nullglob
    local packages=("$bundle_dir"/*"$ext")
    shopt -u nullglob
    (( ${#packages[@]} == 1 )) || die "Expected 1 package ending in $ext in $bundle_dir, found ${#packages[@]}."

    mkdir -p "$dest_dir"
    rm -rf "$new"
    trap 'rm -rf "$new"' EXIT
    cp -PR "${packages[0]}" "$new"
    [[ "$bundle" == "appimage" ]] && chmod 755 "$new"
    [[ "$bundle" == "app" && "$(uname -s)" == "Darwin" ]] && verify_mac_app "$new"

    swap "$target" "$prev" "$new"
    trap - EXIT
    echo "Installed $target"
    if [[ -e "$prev" ]]; then echo "To undo: $(undo_command)"; fi
    echo "Quit and reopen Dingo to use the new version."
}

undo_app() {
    resolve_app_target
    [[ -e "$prev" || -L "$prev" ]] || die "Nothing to undo."
    if [[ -e "$target" || -L "$target" ]]; then
        local tmp
        tmp="$(mktemp -u "$dest_dir/.${name}.swap.XXXXXX")"
        mv "$target" "$tmp"
        if ! mv "$prev" "$target"; then
            mv "$tmp" "$target" || true
            die "Could not restore $prev to $target."
        fi
        if ! mv "$tmp" "$prev"; then
            mv "$target" "$prev" || true
            mv "$tmp" "$target" || true
            die "Could not move $target back to $prev."
        fi
    else
        mv "$prev" "$target"
    fi
    echo "Restored $target"
    if [[ -e "$prev" ]]; then echo "To switch back: $(undo_command)"; fi
    echo "Quit and reopen Dingo to use this version."
}

(( $# <= 1 )) || { usage >&2; exit 1; }
case "${1:-}" in
    "") install_cli ;;
    --app) install_app ;;
    --undo) undo_app ;;
    --help|-h) usage ;;
    *) usage >&2; exit 1 ;;
esac
