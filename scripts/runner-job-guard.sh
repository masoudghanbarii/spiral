#!/usr/bin/env bash
# runner-job-guard.sh - refuse outside pull requests on a self-hosted runner.
#
# GitHub runs this before every job when the runner's .env file names it:
#
#   ACTIONS_RUNNER_HOOK_JOB_STARTED=/absolute/path/to/runner-job-guard.sh
#
# A fork's pull request can edit ci.yml and ask for the self-hosted labels, so
# the check in the workflow is not enough by itself. This one lives on the
# machine, where a pull request cannot change it. Install a copy outside any
# checkout (docs/runner-setup.md). A non-zero exit fails the job before its
# first step runs.
#
# Refused: any event about a pull request whose head repository is not this
# repository, and any event it cannot read. Everything else runs.
set -uo pipefail

refuse() {
  echo "::error::runner-job-guard: $1" >&2
  exit 1
}

event="${GITHUB_EVENT_PATH:-}"
repo="${GITHUB_REPOSITORY:-}"
[ -n "$repo" ] || refuse "GITHUB_REPOSITORY is not set"
[ -n "$event" ] && [ -f "$event" ] || refuse "the event file is missing"

# /usr/bin/python3 rather than PATH: the runner's PATH is not ours to trust.
python="/usr/bin/python3"
[ -x "$python" ] || refuse "$python is missing"

verdict="$("$python" -I - "$event" "$repo" <<'PY'
import json, sys

with open(sys.argv[1], encoding="utf-8") as fh:
    event = json.load(fh)
pr = event.get("pull_request")
if pr is None:
    print("ok")
else:
    # A deleted fork leaves head.repo null: that is an outsider too.
    head = ((pr.get("head") or {}).get("repo") or {}).get("full_name")
    print("ok" if head and head.lower() == sys.argv[2].lower() else "fork")
PY
)" || refuse "the event file could not be read"

case "$verdict" in
  ok) exit 0 ;;
  *) refuse "this pull request comes from outside $repo; it may not run on this machine" ;;
esac
