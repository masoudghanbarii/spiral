#!/usr/bin/env bash
# release.sh - the only way a Spiral release is published (ADR-0001, D16).
#
#   scripts/release.sh preview                 ship master's tip as the next preview
#   scripts/release.sh stable                  promote the newest preview that is at
#                                              least two days old
#   scripts/release.sh stable <preview tag>    promote this one now (an urgent fix)
#
# A preview is a pre-release, vX.Y.Z-preview.N. There is no limit on how many a day.
# release.yml builds it and installs it on the owner's machine. Agents ship with it.
#
# A stable release, vX.Y.Z, is for users: once a week, by .github/workflows/stable.yml,
# or by the owner. It is always the commit of a preview; release.yml refuses any other.
#
# The release gate wants the full CI on the exact tree. An up-to-date pull request already
# proved it; otherwise this dispatches the full CI on master's tip and waits for green.
#
# Owner-maintained and frozen for agents (ADR-0001, D11): agents run it, never edit it.
set -euo pipefail

repo="${REPO:-masoudghanbarii/spiral}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="$PATH:/opt/homebrew/bin"
min_age_seconds=$((2 * 24 * 3600))

usage() {
  echo "usage: release.sh preview | stable [vX.Y.Z-preview.N]" >&2
  exit 2
}

# Every release tag, one per line.
tags() {
  gh api --paginate "repos/$repo/git/matching-refs/tags/v" --jq '.[].ref | sub("^refs/tags/"; "")'
}

commit_of() { # commit_of <tag>
  gh api "repos/$repo/commits/$1" --jq .sha
}

stable_tags() { grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' <<<"$1" | sort -t. -k1.2,1n -k2,2n -k3,3n || true; }

# The next stable number: vYEAR.MONTH.N, one above the month's last.
next_stable() { # next_stable <tags>
  local month last
  month="v$(date -u +%Y).$((10#$(date -u +%m)))"
  last="$(stable_tags "$1" | awk -F. -v m="$month" '$1 "." $2 == m {n = $3} END {print n + 0}')"
  echo "$month.$((last + 1))"
}

next_preview() { # next_preview <tags>
  local base last
  base="$(next_stable "$1")"
  last="$(awk -v p="$base-preview." 'index($0, p) == 1 {n = substr($0, length(p) + 1) + 0; if (n > max) max = n} END {print max + 0}' <<<"$1")"
  echo "$base-preview.$((last + 1))"
}

prove() { # prove <sha> - sets $sha to a commit whose full CI is green
  sha="$1"
  if bash "$here/release_gate.sh" "$sha" "$repo"; then
    return 0
  fi
  local run="" before runs
  runs="repos/$repo/actions/workflows/ci.yml/runs?event=workflow_dispatch&per_page=20"
  # Someone else may be proving this very commit: wait for that run instead.
  run="$(gh api "$runs&head_sha=$sha" --jq '[.workflow_runs[] | select(.status != "completed")][0].id // empty')"
  if [ -z "$run" ]; then
    before="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    gh workflow run ci.yml --repo "$repo" --ref master
    for _ in $(seq 1 30); do
      run="$(gh api "$runs" --jq "[.workflow_runs[] | select(.created_at >= \"$before\")][0].id // empty")"
      [ -n "$run" ] && break
      sleep "${RELEASE_POLL_SECONDS:-5}"
    done
    [ -n "$run" ] || { echo "the dispatched ci run did not appear" >&2; exit 1; }
    # Master may have moved on: release what the run tests.
    sha="$(gh api "repos/$repo/actions/runs/$run" --jq .head_sha)"
  fi
  echo "waiting for full ci on ${sha:0:7}, run $run"
  gh run watch "$run" --repo "$repo" --exit-status --interval 15 >/dev/null
  bash "$here/release_gate.sh" "$sha" "$repo"
}

preview() {
  local all tag existing
  prove "$(gh api "repos/$repo/commits/master" --jq .sha)"
  # Two runs may pick the same number; the slower one looks again.
  for _ in 1 2 3 4 5; do
    existing="$(gh api --paginate "repos/$repo/git/matching-refs/tags/v" \
      --jq ".[] | select(.object.sha == \"$sha\") | .ref | sub(\"^refs/tags/\"; \"\") | select(test(\"-preview\"))" | head -1)"
    if [ -n "$existing" ]; then
      echo "${sha:0:7} is already out as $existing"
      return 0
    fi
    all="$(tags)"
    tag="$(next_preview "$all")"
    if gh release create "$tag" --repo "$repo" --target "$sha" --generate-notes --title "$tag" --prerelease; then
      echo "released $tag; release.yml is building it"
      return 0
    fi
  done
  echo "could not publish a preview of ${sha:0:7}" >&2
  exit 1
}

stable() { # stable [<preview tag>]
  local all tag from="${1:-}" last ahead
  all="$(tags)"
  last="$(stable_tags "$all" | tail -1)"
  if [ -n "$from" ]; then
    grep -qxF -- "$from" <<<"$all" || { echo "there is no preview $from" >&2; exit 1; }
  else
    # Old enough to have been used, and built: a preview without files failed.
    from="$(gh api "repos/$repo/releases?per_page=100" --paginate --jq \
      ".[] | select(.prerelease and (.draft | not) and (.assets | length) > 0
        and (.tag_name | test(\"-preview[.][0-9]+\$\"))
        and (.published_at | fromdate) <= (now - $min_age_seconds))
        | .published_at + \" \" + .tag_name" | sort | tail -1 | cut -d' ' -f2)"
    [ -n "$from" ] || { echo "nothing to release: no preview is two days old yet"; return 0; }
  fi
  sha="$(commit_of "$from")"
  if [ -n "$last" ]; then
    ahead="$(gh api "repos/$repo/compare/$last...$sha" --jq 'if .behind_by == 0 then .ahead_by else 0 end')"
    [ "$ahead" -gt 0 ] || { echo "nothing to release: $from has nothing newer than $last"; return 0; }
  fi
  bash "$here/release_gate.sh" "$sha" "$repo"
  tag="$(next_stable "$all")"
  gh release create "$tag" --repo "$repo" --target "$sha" --title "$tag" --latest \
    --generate-notes ${last:+--notes-start-tag "$last"}
  echo "released $tag from $from; release.yml is building it"
  # stable.yml starts the build itself: a release made with a workflow's token
  # starts no other workflow.
  if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "tag=$tag" >> "$GITHUB_OUTPUT"; fi
}

case "${1:-}" in
  preview) [ $# -eq 1 ] || usage; preview ;;
  stable)
    [ $# -le 2 ] || usage
    if [ $# -eq 2 ]; then
      [[ "$2" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-preview\.[0-9]+$ ]] || usage
    fi
    stable "${2:-}"
    ;;
  *) usage ;;
esac
