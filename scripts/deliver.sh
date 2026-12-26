#!/usr/bin/env bash
# deliver.sh - put a preview on this machine (release.yml, "deliver").
#
#   scripts/deliver.sh <tag> <sha>
#
# Previews may finish building out of order and at the same time. One is
# delivered at a time, and one whose commit is older than the live version is
# left out, so the machine only ever moves forward. Installs, checks, rolls back
# on a failed check, then moves the `deployed` tag: `git log
# deployed..origin/master` lists what is merged and not yet live.
set -euo pipefail

[ $# -eq 2 ] || { echo "usage: deliver.sh <tag> <sha>" >&2; exit 2; }
tag="$1"
sha="$2"
home="${SPIRAL_HOME:-$HOME/.spiral}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [ -z "${DELIVER_LOCKED:-}" ]; then
  mkdir -p "$home"
  # The lock goes when this process does, however it ends.
  exec env DELIVER_LOCKED=1 /usr/bin/lockf -k -t 600 "$home/.deliver.lock" bash "$0" "$@"
fi

git fetch --quiet --force origin refs/tags/deployed:refs/tags/deployed || true
live="$(git rev-parse --quiet --verify 'refs/tags/deployed^{commit}' || true)"
if [ -n "$live" ] && [ "$live" != "$sha" ] && git merge-base --is-ancestor "$sha" "$live"; then
  echo "deliver: ${live:0:7} is live and already contains $tag; nothing to do"
  exit 0
fi

bash "$here/install.sh" --tag "$tag" ${REPO:+--repo "$REPO"} --home "$home"
got="$("$home/current/bin/spiral" --version || true)"
if [ "$got" != "${tag#v}" ]; then
  echo "deliver: the live version is '$got', not ${tag#v}; rolling back" >&2
  bash "$here/rollback.sh" --home "$home"
  exit 1
fi
git tag -f deployed "$sha" >/dev/null
git push --quiet -f origin refs/tags/deployed
echo "deliver: $tag is live"
