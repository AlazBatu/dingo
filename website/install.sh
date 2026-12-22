#!/bin/sh
set -eu

# Dingo installer for macOS and Linux (arm64 and x86_64).
# Downloads a release tarball and installs the dingo binary atomically.

BASE_URL="${DINGO_BASE_URL:-https://github.com/AlazBatu/dingo/releases}"
VERSION="${DINGO_VERSION:-0.1.0-beta.1}"

fail() {
  printf 'dingo-install: %s\n' "$1" >&2
  exit 1
}

need() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

detect_platform() {
  os="$(uname -s)"
  case "$os" in
    Darwin) printf '%s' 'macos' ;;
    Linux) printf '%s' 'linux' ;;
    *) fail "unsupported operating system: $os (macOS and Linux only)" ;;
  esac
}

detect_arch() {
  arch="$(uname -m)"
  case "$arch" in
    arm64|aarch64) printf '%s' 'arm64' ;;
    x86_64|amd64) printf '%s' 'x86_64' ;;
    *) fail "unsupported architecture: $arch (arm64 and x86_64 only)" ;;
  esac
}

platform="$(detect_platform)"
arch="$(detect_arch)"
archive_name="dingo-cli-${VERSION}-${platform}-${arch}-unsigned.tar.gz"

if [ -n "${DINGO_TARBALL_URL:-}" ]; then
  url="$DINGO_TARBALL_URL"
elif [ "$VERSION" = "latest" ]; then
  url="$BASE_URL/latest/$archive_name"
else
  url="$BASE_URL/download/v${VERSION}/$archive_name"
fi

if [ -n "${DINGO_INSTALL_DIR:-}" ]; then
  dest_dir="$DINGO_INSTALL_DIR"
elif [ -d "${HOME:-}/.cargo/bin" ]; then
  dest_dir="$HOME/.cargo/bin"
elif mkdir -p "${HOME:-}/.cargo/bin" 2>/dev/null; then
  dest_dir="$HOME/.cargo/bin"
else
  dest_dir="/usr/local/bin"
fi

tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/dingo-install.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT HUP INT TERM

archive="$tmpdir/dingo.tar.gz"

printf 'Downloading %s\n' "$url"
if command -v curl >/dev/null 2>&1; then
  curl -fsSL "$url" -o "$archive" || fail "download failed: $url"
elif command -v wget >/dev/null 2>&1; then
  wget -qO "$archive" "$url" || fail "download failed: $url"
else
  fail "curl or wget is required to download Dingo"
fi

need tar
mkdir -p "$tmpdir/unpack"
tar -xzf "$archive" -C "$tmpdir/unpack" || fail "could not extract release tarball"

binary="$(find "$tmpdir/unpack" -type f -name dingo | head -n 1)"
[ -n "$binary" ] || fail "release tarball did not contain a dingo binary"
[ -f "$binary" ] || fail "release tarball did not contain a dingo binary"

if ! mkdir -p "$dest_dir" 2>/dev/null || [ ! -w "$dest_dir" ]; then
  fail "install directory is not writable: $dest_dir (set DINGO_INSTALL_DIR to a writable directory)"
fi

dest="$dest_dir/dingo"

# Stage in the destination directory, then mv into place. The rename gives the
# binary a fresh inode, so Apple Silicon macOS never serves a stale vnode
# code-signing (CDHash) cache entry that makes the next launch exit 137.
staged="$(mktemp "$dest_dir/.dingo.new.XXXXXX")"
trap 'rm -rf "$tmpdir" "$staged"' EXIT HUP INT TERM
cp "$binary" "$staged"
chmod 755 "$staged"
mv -f "$staged" "$dest"

printf 'Installed %s\n' "$dest"
if "$dest" --version >/dev/null 2>&1; then
  printf 'Dingo %s is ready.\n' "$("$dest" --version)"
else
  printf 'Warning: %s --version failed. Check the archive and your platform.\n' "$dest" >&2
fi
