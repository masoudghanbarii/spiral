#!/usr/bin/env bash
# release_gate.sh - the release gate (ADR-0001, D16). Adapted from NyxProtocol's deploy gate.
#
# A commit may be released only when the FULL CI passed on exactly the tree that ships.
# Two proofs are accepted:
#   * direct: a green manually dispatched `ci` run (always "full") on the released commit;
#   * pull request: the released commit is the merge commit of a pull request whose final
#     head commit has a green `ci` pull_request run, and that head already contained
#     master's tip at merge time (so the tested tree is the tree that landed).
# A commit is content-addressed, so either proof certifies every file in the release.
#
# Usage: release_gate.sh <sha> <owner/repo>      (needs `gh` and GH_TOKEN)
# Exit: 0 proven, 1 not proven, 2 usage.
#
# Owner-maintained and frozen for agents (ADR-0001, D11).
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: release_gate.sh <sha> <owner/repo>" >&2
  exit 2
fi
sha="$1"
repo="$2"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "bad sha: $sha" >&2; exit 2; }
short="${sha:0:7}"

# Proof 1: a green dispatched (full) ci run on the released commit itself.
direct="$(gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$sha&event=workflow_dispatch&per_page=50" \
  -q '[.workflow_runs[] | select(.conclusion == "success")] | length')"
if [ "${direct:-0}" -ge 1 ]; then
  echo "ok   $short full ci green on the released commit (dispatched run)"
  exit 0
fi

# Proof 2: the commit is the merge commit of an up-to-date pull request with green full ci.
pr="$(gh api "repos/$repo/commits/$sha/pulls" \
  -q ".[] | select(.merged_at != null and .merge_commit_sha == \"$sha\") | .number" | head -1)"
if [ -z "$pr" ]; then
  echo "FAIL $short is not the merge commit of a pull request and has no dispatched full ci run"
  exit 1
fi

head="$(gh api "repos/$repo/pulls/$pr" -q .head.sha)"
parent="$(gh api "repos/$repo/commits/$sha" -q '.parents[0].sha')"
behind="$(gh api "repos/$repo/compare/$parent...$head" -q .behind_by)"
if [ "$behind" != 0 ]; then
  echo "FAIL $short PR #$pr was $behind commit(s) behind master when merged (not tested on the landed tree)"
  exit 1
fi

run="$(gh api "repos/$repo/actions/workflows/ci.yml/runs?head_sha=$head&event=pull_request&per_page=50" \
  -q '[.workflow_runs[] | select(.conclusion == "success")][0].id // empty')"
if [ -z "$run" ]; then
  echo "FAIL $short PR #$pr has no green ci run on its final commit ${head:0:7}"
  exit 1
fi

good="$(gh api "repos/$repo/actions/runs/$run/jobs" --paginate \
  -q '[.jobs[] | select(.name == "ci ok") | select(.conclusion == "success")] | length' | paste -sd+ - | bc)"
if [ "${good:-0}" -ge 1 ]; then
  echo "ok   $short PR #$pr full ci green on ${head:0:7} (up to date at merge)"
  exit 0
fi
echo "FAIL $short PR #$pr ci run $run has no successful 'ci ok' job"
exit 1
