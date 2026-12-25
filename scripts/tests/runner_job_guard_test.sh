#!/usr/bin/env bash
# runner_job_guard_test.sh - which jobs scripts/runner-job-guard.sh lets
# onto the self-hosted runner, and that ci.yml sends forks elsewhere.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

if [ ! -x /usr/bin/python3 ]; then
  echo "runner_job_guard_test: skipped (no /usr/bin/python3)"
  exit 0
fi

expect() { # expect <0|1> <what> <event json>
  local rc=0
  printf '%s' "$3" > "$work/event.json"
  GITHUB_REPOSITORY=owner/spiral GITHUB_EVENT_PATH="$work/event.json" \
    "$ROOT/scripts/runner-job-guard.sh" >/dev/null 2>&1 || rc=$?
  [ "$rc" = "$1" ] || { echo "FAIL: $2: expected exit $1, got $rc" >&2; exit 1; }
}

expect 0 "a push runs" '{"ref": "refs/heads/master"}'
expect 0 "a release runs" '{"release": {"tag_name": "v1.0.0"}}'
expect 0 "our own branch runs" '{"pull_request": {"head": {"repo": {"full_name": "owner/spiral"}}}}'
expect 1 "a fork is refused" '{"pull_request": {"head": {"repo": {"full_name": "someone/spiral"}}}}'
expect 1 "a known contributor's fork is refused" \
  '{"pull_request": {"author_association": "CONTRIBUTOR", "head": {"repo": {"full_name": "friend/spiral"}}}}'
expect 1 "a deleted fork is refused" '{"pull_request": {"head": {"repo": null}}}'
expect 1 "an unreadable event is refused" 'not json'

rc=0
GITHUB_REPOSITORY=owner/spiral GITHUB_EVENT_PATH="$work/none" \
  "$ROOT/scripts/runner-job-guard.sh" >/dev/null 2>&1 || rc=$?
[ "$rc" = 1 ] || { echo "FAIL: a missing event must be refused" >&2; exit 1; }

# Every ci.yml job that can run for a pull request must test for a fork before
# it reads CI_RUNNER. The `checks` job never runs for one.
python3 - "$ROOT/.github/workflows/ci.yml" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
jobs = re.split(r"(?m)^  (?=[\w-]+:$)", text.split("\njobs:\n", 1)[1])
bad = []
for job in filter(str.strip, jobs):
    name = job.split(":", 1)[0]
    if "if: github.event_name != 'pull_request'" in job:
        continue
    runs_on = re.search(r"runs-on: (.*)", job).group(1)
    fork = runs_on.find("head.repo.full_name != github.repository")
    if "CI_RUNNER" in runs_on and not 0 <= fork < runs_on.find("CI_RUNNER"):
        bad.append(name)
if bad:
    sys.exit("FAIL: fork pull requests can reach CI_RUNNER in: " + ", ".join(bad))
PY

echo "runner_job_guard_test: ok"
