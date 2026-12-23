#!/usr/bin/env bash
# Publish website/ to https://dingo.baturella.com.
#
#   DINGO_SITE_HOST=<ssh host> ./scripts/deploy-site.sh [git ref]
#
# Publishes what is committed at the ref (default: origin/main), never the
# working tree. The version it replaces stays on the server and comes back if
# the new one does not start.
set -euo pipefail

host="${DINGO_SITE_HOST:?set DINGO_SITE_HOST to the SSH host of the web server}"
ref="${1:-origin/main}"

cd "$(dirname "${BASH_SOURCE[0]}")/.."
if [ $# -eq 0 ]; then
  git fetch --quiet origin main
fi
commit="$(git rev-parse --verify --short "${ref}^{commit}")"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
git archive "$commit" website scripts/site | tar -x -C "$stage"
mv "$stage/website" "$stage/public"
rm "$stage/public/README.md"
mv "$stage/scripts/site/compose.yaml" "$stage/scripts/site/nginx.conf" "$stage/"
rm -r "$stage/scripts"
chmod -R u=rwX,go=rX "$stage"

echo "Publishing $commit to $host"
COPYFILE_DISABLE=1 tar --no-xattrs -czf - -C "$stage" public compose.yaml nginx.conf |
  ssh -o BatchMode=yes "$host" '
    set -eu
    mkdir -p /srv/dingo-site
    cd /srv/dingo-site
    parts="public compose.yaml nginx.conf"

    rm -rf next
    mkdir next
    tar -xzf - -C next --no-same-owner
    (cd next && docker compose config --quiet)

    rm -rf previous
    mkdir previous
    for part in $parts; do
      if [ -e "$part" ]; then mv "$part" previous/; fi
      mv "next/$part" "$part"
    done
    rmdir next

    # The mounts follow the old files, so the container has to be recreated.
    if docker compose up -d --wait --wait-timeout 60 --force-recreate; then
      exit 0
    fi
    docker compose logs --tail 20 || true
    if [ -e previous/compose.yaml ]; then
      echo "The new version did not start. Restoring the previous one." >&2
      for part in $parts; do
        rm -rf "$part"
        mv "previous/$part" "$part"
      done
      docker compose up -d --wait --wait-timeout 60 --force-recreate
    fi
    exit 1
  '

live="$stage/live.html"
for _ in 1 2 3 4 5 6; do
  # Asked from the server: a new DNS record can take a while to reach this computer.
  if ssh -o BatchMode=yes "$host" 'curl -fsS --max-time 10 https://dingo.baturella.com/' >"$live" &&
    cmp -s "$live" "$stage/public/index.html"; then
    echo "Live: https://dingo.baturella.com ($commit)"
    exit 0
  fi
  sleep 3
done
echo "The container runs, but https://dingo.baturella.com does not serve $commit." >&2
exit 1
