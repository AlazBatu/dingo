#!/bin/sh
set -eu

# Dingo installer for macOS and Linux (arm64 and x86_64).
# Downloads a release tarball, verifies its SHA-256 checksum, and installs the
# dingo binary atomically.

BASE_URL="${DINGO_BASE_URL:-https://github.com/AlazBatu/dingo/releases}"
VERSION="${DINGO_VERSION:-0.2.0}"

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
    x86_64|amd64) printf '%s' 'x64' ;;
    *) fail "unsupported architecture: $arch (arm64 and x64 only)" ;;
  esac
}

download() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$2" "$1"
  else
    fail "curl or wget is required to download Dingo"
  fi
}

# Prints the newest stable tag, or the newest pre-release when no stable release
# exists. GitHub's own /releases/latest returns 404 in the pre-release-only case.
newest_tag() {
  tr ',' '\n' <"$1" | awk '
    /"tag_name"[ ]*:/ { tag = $0; sub(/.*"tag_name"[ ]*:[ ]*"/, "", tag); sub(/".*/, "", tag) }
    /"prerelease"[ ]*:[ ]*false/ { stable = tag; exit }
    /"prerelease"[ ]*:[ ]*true/ { if (pre == "") pre = tag }
    END { print (stable != "" ? stable : pre) }
  '
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum <"$1" | awk '{ print $1 }'
  else
    shasum -a 256 <"$1" | awk '{ print $1 }'
  fi
}

tmpdir="$(mktemp -d "${TMPDIR:-/tmp}/dingo-install.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT HUP INT TERM

platform="$(detect_platform)"
arch="$(detect_arch)"

if [ -n "${DINGO_TARBALL_URL:-}" ]; then
  url="$DINGO_TARBALL_URL"
else
  if [ "$VERSION" = "latest" ]; then
    if [ -n "${DINGO_API_URL:-}" ]; then
      api_url="$DINGO_API_URL"
    elif [ -z "${DINGO_BASE_URL:-}" ]; then
      api_url="https://api.github.com/repos/AlazBatu/dingo/releases?per_page=100"
    else
      fail "cannot resolve the latest version from DINGO_BASE_URL; set DINGO_VERSION to an exact version, or DINGO_API_URL to a GitHub-style releases list"
    fi
    download "$api_url" "$tmpdir/releases.json" || fail "could not look up the latest release: $api_url (set DINGO_VERSION to an exact version)"
    VERSION="$(newest_tag "$tmpdir/releases.json")"
    VERSION="${VERSION#v}"
    [ -n "$VERSION" ] || fail "no published release found at $api_url"
  fi
  case "$VERSION" in
    *[!0-9A-Za-z.+_-]*) fail "invalid version: $VERSION" ;;
  esac
  archive_name="dingo-cli-${VERSION}-${platform}-${arch}-unsigned.tar.gz"
  release_url="$BASE_URL/download/v${VERSION}"
  url="$release_url/$archive_name"
fi

# Decide what the archive must hash to before downloading it. An empty value
# means the user explicitly opted out.
if [ -n "${DINGO_SHA256:-}" ]; then
  expected="$DINGO_SHA256"
elif [ "${DINGO_SKIP_CHECKSUM:-}" = "1" ]; then
  expected=""
elif [ -n "${DINGO_TARBALL_URL:-}" ]; then
  fail "DINGO_TARBALL_URL needs DINGO_SHA256 set to the archive checksum (or DINGO_SKIP_CHECKSUM=1 to install it unverified)"
else
  sums_url="$release_url/SHA256SUMS.txt"
  download "$sums_url" "$tmpdir/SHA256SUMS.txt" || fail "could not download checksums, refusing to install unverified: $sums_url"
  expected="$(tr -d '\r' <"$tmpdir/SHA256SUMS.txt" | awk -v name="$archive_name" '$2 == name || $2 == "*" name { print $1; exit }')"
  [ -n "$expected" ] || fail "no checksum for $archive_name in $sums_url (this platform may not have a release build)"
fi

if [ -n "$expected" ]; then
  command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 ||
    fail "sha256sum or shasum is required to verify the download"
  expected="$(printf '%s' "$expected" | tr 'A-F' 'a-f')"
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

archive="$tmpdir/dingo.tar.gz"

printf 'Downloading %s\n' "$url"
download "$url" "$archive" || fail "download failed: $url"

if [ -n "$expected" ]; then
  actual="$(sha256_of "$archive")"
  [ "$actual" = "$expected" ] || fail "checksum mismatch for $url (expected $expected, got $actual); nothing was installed"
  printf 'Verified SHA-256 %s\n' "$actual"
else
  printf 'Warning: DINGO_SKIP_CHECKSUM=1, installing an UNVERIFIED archive.\n' >&2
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

# Start it before it replaces a version that works. The system says itself why it cannot.
if ! version="$("$staged" --version 2>"$tmpdir/start-error")"; then
  cat "$tmpdir/start-error" >&2
  if grep -q 'GLIBC_' "$tmpdir/start-error"; then
    fail "this Linux system is older than the ones Dingo is built for (glibc 2.35, as in Ubuntu 22.04 or Debian 12); nothing was installed"
  fi
  fail "the downloaded dingo does not start on this computer; nothing was installed"
fi
mv -f "$staged" "$dest"

printf 'Installed %s\n' "$dest"
printf 'Dingo %s is ready.\n' "$version"
case ":$PATH:" in
  *":$dest_dir:"*) ;;
  *)
    printf '\nYour shell does not look in %s yet. Run this line, and add it to ~/.zshrc or ~/.bashrc:\n' "$dest_dir"
    printf '  export PATH="%s:$PATH"\n' "$dest_dir"
    ;;
esac
