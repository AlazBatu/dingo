# Dingo website

Static product site for `dingo.baturella.com`. No build step, no external CDN, no
web fonts. Plain HTML, CSS, and JavaScript.

## Files

| File | Purpose |
|---|---|
| `index.html` | Product page: hero, features, install, quick start, FAQ, footer. |
| `styles.css` | Dark charcoal theme, light theme, responsive layout, reduced motion. |
| `app.js` | Theme preference (`localStorage`, `prefers-color-scheme`) and copy button. |
| `install.sh` | Installer for macOS and Linux on arm64 or x86_64. |
| `README.md` | This deployment and maintenance note. Not required at runtime. |

Upload `index.html`, `styles.css`, `app.js`, and `install.sh` to the site root.

## Local preview

```sh
python3 -m http.server 8080 --directory website
```

Open <http://localhost:8080/>. Stop the server with `Ctrl+C`.

## Publish to Hostinger

This site has not been deployed from this workspace. Publishing needs Hostinger
access (hPanel File Manager or FTP/SFTP); that access is not part of the
repository.

1. Open hPanel → **Files** → **File Manager** (or connect with FTP/SFTP).
2. Open `public_html` for `dingo.baturella.com`.
3. Upload the contents of `website/` into `public_html` itself. Do not create a
   nested `website/` directory. Keep `index.html`, `styles.css`, `app.js`, and
   `install.sh` at the same root.
4. Confirm the installer is reachable at
   `https://dingo.baturella.com/install.sh`.
5. In hPanel, open **Security** → **SSL** and enable **Force HTTPS**. Wait for
   the certificate to become active before testing.
6. Visit the domain in a private window and check both themes, the mobile
   layout, and the copy button.

`README.md` does not need to be public.

## Release archives

The installer downloads a CLI tarball and looks for a file named `dingo` inside
it. `scripts/ci/package_artifacts.py` produces CLI archives named
`dingo-cli-<version>[-<label>]-<platform>-<arch>-unsigned.tar.gz` on macOS and
Linux (and `.zip` on Windows). Release archives are **not published yet**.
Until they are uploaded at these exact paths, the default URLs return **404**
and installation fails. Build from a checkout with `./scripts/install-local.sh`
in the meantime.

Expected layout once releases are published:

| Variable | Default URL |
|---|---|
| `DINGO_VERSION=latest` (default) | `https://dingo.baturella.com/releases/latest/dingo-cli-latest-<platform>-<arch>-unsigned.tar.gz` |
| `DINGO_VERSION=1.2.3` | `https://dingo.baturella.com/releases/download/v1.2.3/dingo-cli-1.2.3-<platform>-<arch>-unsigned.tar.gz` |

Platform and architecture values:

- `macos` with `aarch64` (Apple Silicon) or `x86_64` (Intel)
- `linux` with `aarch64` (arm64) or `x86_64`

The installer always requests `-unsigned.tar.gz` archives, matching the
packaging pipeline, and does not support labeled archives; use
`DINGO_TARBALL_URL` for a custom filename.

## Installer options

```sh
DINGO_VERSION=1.2.3 ./install.sh
DINGO_TARBALL_URL=https://example.com/dingo.tar.gz ./install.sh
DINGO_INSTALL_DIR="$HOME/bin" ./install.sh
```

- `DINGO_TARBALL_URL` overrides the computed URL. The tarball may contain the
  binary at any depth.
- `DINGO_INSTALL_DIR` overrides the destination directory. Without it the
  installer uses `~/.cargo/bin`, creating that directory when needed, and falls
  back to `/usr/local/bin`.
- `DINGO_BASE_URL` overrides `https://dingo.baturella.com/releases`.
- The binary is staged in the destination directory and moved into place with
  `mv`. This gives it a fresh inode, which avoids the stale Apple Silicon
  code-signing cache that can terminate a replaced binary with exit 137.
- `curl` or `wget` plus `tar` are required. On a failed download, extraction, or
  install, the script exits non-zero and removes its temporary files.

## Checks

```sh
sh -n website/install.sh
python3 -m http.server 8080 --directory website
```

The page has no external requests. Verify all local assets return `200`, check
390px and 1280px widths for horizontal overflow, and check every in-page link
points to an existing `id`.
