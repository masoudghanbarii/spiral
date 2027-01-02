#!/usr/bin/env bash
# ci_queue_hygiene (docs/adr/0003-ci-throughput.md, 2026-12-25) - the Nyx
# policy, ported for Spiral + one Spiral-specific addition.
#
# WHY: burst nights queue 10+ PRs on one runner (2026-12-24 23:37: a 9-PR burst
# in 60s => ~96 min of serial queue), and at least one run FAILED with NO job
# ever started ("failure" with started=- on both jobs - phantom red, run
# 51676335948), burning an agent cycle for nothing. Cancellation/rerun is a
# SCRIPTED policy, never an ad-hoc manual sweep:
#
#   CANCEL only runs that are
#     - status QUEUED (never started - zero work to waste), AND
#     - on a branch whose PR is NOT open (closed/merged or deleted branch).
#   Queued or in-progress runs of open PRs are NEVER touched; a running check
#   is someone's release-gate evidence.
#
#   RERUN only runs that are
#     - conclusion CANCELLED, OR the Spiral PHANTOM case: conclusion FAILURE
#       with zero jobs that ever started (claimed-then-dropped on a busy
#       runner), AND
#     - their PR is still OPEN, AND
#     - no ci run for that head sha is in flight, AND
#     - younger than 6h AND run_attempt == 1 (never auto-loop; a persistent
#       phantom/cancel means a human decision).
#
# Usage: scripts/ci_queue_hygiene.sh [--dry-run]
set -uo pipefail
REPO="masoudghanbarii/spiral"
DRY=0
[[ "${1:-}" == "--dry-run" ]] && DRY=1

cancelled=0; reran=0

# Pull-request runs only: a dispatched run on master is a release's proof.
# ── Cancel arm: queued runs of dead PRs / deleted branches ──────────────────
queued=$(gh run list -R "$REPO" --limit 60 --json databaseId,headBranch,workflowName,status,event \
  -q '.[] | select(.status == "queued" and .workflowName == "ci" and .event == "pull_request") | "\(.databaseId)\t\(.headBranch)"' 2>/dev/null)
if [[ -n ${queued:-} ]]; then
  while IFS=$'\t' read -r run_id branch; do
    [[ -n ${run_id:-} ]] || continue
    state=$(gh pr view "$branch" -R "$REPO" --json state -q .state 2>/dev/null || echo "GONE")
    if [[ "$state" != "OPEN" ]]; then
      if (( DRY )); then
        echo "DRY-CANCEL run $run_id (branch $branch: $state, queued only)"
      else
        gh run cancel "$run_id" -R "$REPO" --quiet >/dev/null 2>&1 \
          && echo "cancelled run $run_id (branch $branch: $state - queued, PR not open)" \
          || echo "cancel refused for $run_id (already gone)"
      fi
      cancelled=$((cancelled+1))
    fi
  done <<< "$queued"
fi

# ── Rerun arm: cancelled OR phantom-failed runs of still-open PRs ────────────
inflight_shas=$(gh run list -R "$REPO" --limit 100 --json headSha,workflowName,status \
  -q '[.[] | select(.workflowName == "ci" and (.status == "queued" or .status == "in_progress")) | .headSha] | join(" ")' 2>/dev/null)

candidates=$(gh api --paginate "repos/$REPO/actions/workflows/ci.yml/runs?per_page=60" \
  -q '.workflow_runs[] | select(.conclusion == "cancelled" or (.conclusion == "failure")) | "\(.id)\t\(.head_branch)\t\(.head_sha)\t\(.created_at)\t\(.conclusion)"' 2>/dev/null)
if [[ -n ${candidates:-} ]]; then
  while IFS=$'\t' read -r run_id branch sha created_at conclusion; do
    [[ -n ${run_id:-} ]] || continue
    state=$(gh pr view "$branch" -R "$REPO" --json state -q .state 2>/dev/null || echo "GONE")
    [[ "$state" == "OPEN" ]] || continue
    # The branch must STILL be on this run's sha: a same-branch supersede (a
    # newer push cancelled the older run) must NOT be rerun - the newer sha is
    # the truth. Only an orphaned run whose branch didn't move is rerun-able.
    head_sha=$(gh pr view "$branch" -R "$REPO" --json headRefOid -q .headRefOid 2>/dev/null || echo "")
    [[ "$head_sha" == "$sha" ]] || continue
    if [[ " ${inflight_shas} " == *" ${sha} "* ]]; then continue; fi
    created_epoch=$(python3 - "$created_at" <<'PY'
import sys, datetime
try:
    print(int(datetime.datetime.fromisoformat(sys.argv[1].replace("Z", "+00:00")).timestamp()))
except Exception:
    print(0)
PY
)
    age_s=$(( $(date -u +%s) - created_epoch ))
    if (( age_s > 21600 )); then continue; fi
    attempt=$(gh api "repos/$REPO/actions/runs/$run_id" -q .run_attempt 2>/dev/null || echo "2")
    [[ "$attempt" == "1" ]] || continue
    if [[ "$conclusion" == "failure" ]]; then
      # Phantom only: EVERY job failed without ever starting on a runner.
      started=$(gh api "repos/$REPO/actions/runs/$run_id/jobs" \
        -q '[.jobs[] | select(.started_at == null) | .id] | length' 2>/dev/null || echo "0")
      total=$(gh api "repos/$REPO/actions/runs/$run_id/jobs" -q '.jobs | length' 2>/dev/null || echo "0")
      [[ "$total" != "0" && "$started" == "$total" ]] || continue
      kind="phantom (no job ever started)"
    else
      kind="cancelled"
    fi
    if (( DRY )); then
      echo "DRY-RERUN run $run_id (open PR $branch, sha ${sha:0:8}, $kind, age ${age_s}s)"
    else
      if gh run rerun "$run_id" -R "$REPO" >/dev/null 2>&1; then
        echo "rerun $run_id (open PR $branch, sha ${sha:0:8}, $kind, age ${age_s}s)"; reran=$((reran+1))
      else
        echo "rerun refused for $run_id (attempt cap / gone) - PR $branch keeps the manual path"
      fi
    fi
  done <<< "$candidates"
fi

echo "hygiene sweep $(date -u +%FT%TZ) done: cancelled=$cancelled reran=$reran (dry=$DRY)"
