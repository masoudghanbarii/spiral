#!/usr/bin/env bash
# release.sh - owner-run release of master's tip (ADR-0001, D16).
#
#   scripts/release.sh v0.2.0
#   scripts/release.sh v0.2.0-preview.1   a preview: built and published, never
#                                         delivered or offered as an update
#
# Agent pull requests are often merged while a little behind master, so the merge commit
# has no pull-request proof for the release gate. This script gives the tip the direct
# proof instead: it dispatches the full CI on master's tip, waits for green, then creates
# the GitHub Release, which starts release.yml. Once the release loop exists (Phase 3,
# issue R1) the reactor does this by policy.
#
# Owner-maintained and frozen for agents (ADR-0001, D11).
set -euo pipefail

tag="${1:-}"
repo="${REPO:-masoudghanbarii/spiral}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-preview\.[0-9]+)?$ ]] || { echo "usage: release.sh vMAJOR.MINOR.PATCH[-preview.N]" >&2; exit 2; }
kind=(--latest)
case "$tag" in *-preview.*) kind=(--prerelease) ;; esac
export PATH="/opt/homebrew/bin:$PATH"

sha="$(gh api "repos/$repo/commits/master" -q .sha)"
echo "master tip: ${sha:0:7}"

# git/ref is the exact lookup. git/refs also answers for longer names, so a
# preview (v1.2.3-preview.1) would make its own release (v1.2.3) look taken.
if gh api "repos/$repo/git/ref/tags/$tag" >/dev/null 2>&1; then
  echo "tag $tag already exists" >&2
  exit 1
fi

proof="$(gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$sha&event=workflow_dispatch&per_page=50" \
  -q '[.workflow_runs[] | select(.conclusion == "success")] | length')"
if [ "$proof" -lt 1 ]; then
  before="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  gh workflow run ci.yml --repo "$repo" --ref master
  run=""
  for _ in $(seq 1 30); do
    run="$(gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$sha&event=workflow_dispatch&per_page=10" \
      -q "[.workflow_runs[] | select(.created_at >= \"$before\")][0].id // empty")"
    [ -n "$run" ] && break
    sleep 5
  done
  [ -n "$run" ] || { echo "the dispatched ci run did not appear" >&2; exit 1; }
  echo "waiting for full ci, run $run"
  gh run watch "$run" --repo "$repo" --exit-status --interval 15 >/dev/null
fi

bash "$(dirname "$0")/release_gate.sh" "$sha" "$repo"

gh release create "$tag" --repo "$repo" --target "$sha" --generate-notes --title "$tag" "${kind[@]}"
echo "released $tag; release.yml is building it"
