# Dingo website

Static product site. No build step and no requests to other hosts. Plain HTML, CSS
and JavaScript; the desert scene uses three.js, which is served from `vendor/`.

## Files

| Path | Purpose |
|---|---|
| `index.html` | The page: styles, copy, the three.js scene, the download and the copy buttons. |
| `mark.svg` | Tab icon. Same drawing as `desktop/icons/dingo-small.svg`. |
| `img/` | App screenshots with demo data. `-m` files are crops for phones. |
| `vendor/three.js` | The parts of three.js 0.186.1 the scene uses, as one minified module. |
| `vendor/gabarito.woff2` | Heading font, Latin letters only (SIL Open Font License). |
| `install.sh` | Installer for macOS and Linux on arm64 or x86_64. |
| `install.ps1` | Installer for Windows: the command line tool and, on x64, the desktop app. |
| `README.md` | This deployment and maintenance note. Not required at runtime. |

Everything here except `README.md` is published. Keep `install.sh` and
`install.ps1` in this folder: the install commands on the page and in the main
README fetch them from GitHub at this path.

The dingo faces and the logo are exported from the app's own drawing code. When
the app's look changes, replace them and the screenshots here too.

## Local preview

```sh
python3 -m http.server 8080 --directory website
```

Open <http://localhost:8080/>. Stop the server with `Ctrl+C`.

## Publish

The site is live at <https://dingo.baturella.com>. A push to `main` does not
update it. After the change is on `main`, run:

```sh
DINGO_SITE_HOST=<ssh host> ./scripts/deploy-site.sh
```

`DINGO_SITE_HOST` is the web server's name in your `~/.ssh/config`. The login
must be able to write `/srv/dingo-site` and run Docker. The script publishes the
committed files of `origin/main`, or of the ref you pass, and checks that the
live page matches. The site is unavailable for a few seconds while its container
restarts. If the new version does not start, the script restores the previous
one.

To go back to an older version, pass a commit that has `scripts/site/`:
`./scripts/deploy-site.sh <commit>`.

| Path | Purpose |
|---|---|
| `scripts/deploy-site.sh` | Uploads the site and restarts its container. |
| `scripts/site/compose.yaml` | The container: nginx behind the server's Traefik, which also gets and renews the certificate. |
| `scripts/site/nginx.conf` | Caching, compression and security headers. |

The security headers allow only files from the site itself. To load something
from another host, change `Content-Security-Policy` in `nginx.conf` too.

## Release archives

The installer downloads a CLI tarball and looks for a file named `dingo` inside
it. `scripts/ci/package_artifacts.py` produces CLI archives named
`dingo-cli-<version>[-<label>]-<platform>-<arch>-unsigned.tar.gz` on macOS and
Linux (and `.zip` on Windows).

Every release must also carry the combined `SHA256SUMS.txt` that the packaging
workflow produces. The installers refuse to install when that file is missing,
has no entry for the archive, or does not match it.

| Variable | Release used |
|---|---|
| unset | The version pinned at the top of the script. |
| `DINGO_VERSION=1.2.3` | `https://github.com/AlazBatu/dingo/releases/download/v1.2.3/` |
| `DINGO_VERSION=latest` | The newest stable release, or the newest pre-release if there is no stable one. |

Platform and architecture values:

- `macos` with `arm64` (Apple Silicon) or `x64` (Intel)
- `linux` with `arm64` or `x64`

The installer always requests `-unsigned.tar.gz` archives, matching the
packaging pipeline, and does not support labeled archives; use
`DINGO_TARBALL_URL` with `DINGO_SHA256` for a custom filename.

## Installer options

```sh
DINGO_VERSION=1.2.3 ./install.sh
DINGO_VERSION=latest ./install.sh
DINGO_TARBALL_URL=https://example.com/dingo.tar.gz DINGO_SHA256=<sha256> ./install.sh
DINGO_INSTALL_DIR="$HOME/bin" ./install.sh
```

- `DINGO_TARBALL_URL` overrides the computed URL. The tarball may contain the
  binary at any depth. It requires `DINGO_SHA256`. (`install.ps1` uses
  `DINGO_ZIP_URL`.)
- `DINGO_SHA256` is the expected SHA-256 of the archive. It replaces the lookup
  in `SHA256SUMS.txt`.
- `DINGO_SKIP_CHECKSUM=1` installs without verification and prints a warning.
- `DINGO_INSTALL_DIR` overrides the destination directory. Without it the
  installer uses `~/.cargo/bin`, creating that directory when needed, and falls
  back to `/usr/local/bin`.
- `DINGO_CLI_ONLY=1` (`install.ps1`) leaves the desktop app out. So does
  `DINGO_ZIP_URL`. The app is installed silently with its own installer.
- `DINGO_BASE_URL` overrides `https://github.com/AlazBatu/dingo/releases`. The
  mirror must serve `download/v<version>/SHA256SUMS.txt` next to the archives.
  With `DINGO_VERSION=latest` it also needs `DINGO_API_URL`, a URL that returns
  a GitHub-style releases list.
- The binary is staged in the destination directory and moved into place with
  `mv`. This gives it a fresh inode, which avoids the stale Apple Silicon
  code-signing cache that can terminate a replaced binary with exit 137.
- `curl` or `wget`, `tar`, and `sha256sum` or `shasum` are required. On a failed download, extraction, or
  install, the script exits non-zero and removes its temporary files.

## Checks

```sh
sh -n website/install.sh
python3 scripts/ci/test_install_sh.py
python3 -m http.server 8080 --directory website
```

The download buttons pick the file for the visitor's system from the links under
them and download it from GitHub. `scripts/release.py bump` sets the version they
use, so publish the site after each release.

The page has no external requests. Verify all local assets return `200`, check
390px and 1280px widths for horizontal overflow, and check every in-page link
points to an existing `id`.
