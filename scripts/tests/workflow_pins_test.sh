#!/usr/bin/env bash
# Test for scripts/check_workflow_pins.py (issue #362, deliverable 4).
#
# Verifies: the real workflows pass the check against the baseline;
# a fixture workflow with a branch-like ref fails; a new mutable ref
# not in the baseline fails; SHA-pinned refs pass; stale baseline
# entries fail.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
CHECK="$REPO_ROOT/scripts/check_workflow_pins.py"
BASELINE="$REPO_ROOT/scripts/workflow_pin_baseline.txt"
AUDIT="$REPO_ROOT/docs/audit/workflow-pins.md"

WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# Run the check against a fixture workflows dir + fixture baseline,
# with the real audit report. Expects a specific exit code.
run_check() {
    local workflows_dir="$1" baseline="$2" expected_code="$3" label="$4"
    local code=0
    python3 "$CHECK" --workflows "$workflows_dir" --baseline "$baseline" \
        >/dev/null 2>"$WORKDIR/stderr" || code=$?
    if [ "$code" -ne "$expected_code" ]; then
        echo "--- check output ---" >&2
        cat "$WORKDIR/stderr" >&2
        fail "$label: expected exit $expected_code, got $code"
    fi
}

# --- 1. The real workflows pass against the real baseline. ----------
run_check "$REPO_ROOT/.github/workflows" "$BASELINE" 0 "real workflows"

# --- 2. A fixture with only SHA pins passes (no baseline needed). ---
SHA_WORKFLOWS="$WORKDIR/sha-pinned"
mkdir -p "$SHA_WORKFLOWS"
cat > "$SHA_WORKFLOWS/ci.yml" <<'YAML'
jobs:
  build:
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
      - uses: actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0
YAML
printf '# empty baseline\n' > "$WORKDIR/empty_baseline.txt"
run_check "$SHA_WORKFLOWS" "$WORKDIR/empty_baseline.txt" 0 "sha-pinned fixture"

# --- 3. A branch-like ref fails, even with an empty baseline. -------
BRANCH_WORKFLOWS="$WORKDIR/branch-ref"
mkdir -p "$BRANCH_WORKFLOWS"
cat > "$BRANCH_WORKFLOWS/ci.yml" <<'YAML'
jobs:
  build:
    steps:
      - uses: actions/checkout@main
      - uses: some/action@v1
YAML
run_check "$BRANCH_WORKFLOWS" "$WORKDIR/empty_baseline.txt" 1 "branch-like ref"

# --- 4. A new mutable ref not in the baseline fails. -----------------
NEW_REF_WORKFLOWS="$WORKDIR/new-ref"
mkdir -p "$NEW_REF_WORKFLOWS"
cat > "$NEW_REF_WORKFLOWS/ci.yml" <<'YAML'
jobs:
  build:
    steps:
      - uses: actions/checkout@v7
      - uses: actions/setup-ruby@v9
YAML
run_check "$NEW_REF_WORKFLOWS" "$BASELINE" 1 "unbaselined mutable ref"

# --- 5. A baselined ref missing from the audit report fails. ---------
STALE_AUDIT="$WORKDIR/stale-audit"
mkdir -p "$STALE_AUDIT/docs/audit"
# The check derives the audit path from the script location, so to
# test the audit-missing branch we copy the script into a fake tree.
mkdir -p "$STALE_AUDIT/scripts"
cp "$CHECK" "$STALE_AUDIT/scripts/check_workflow_pins.py"
cp "$BASELINE" "$STALE_AUDIT/scripts/workflow_pin_baseline.txt"
# Audit report without any of the baselined refs.
printf '# audit\n\nnothing resolved here\n' \
    > "$STALE_AUDIT/docs/audit/workflow-pins.md"
# Workflow that uses baselined refs (so the entries are not stale).
mkdir -p "$STALE_AUDIT/.github/workflows"
cat > "$STALE_AUDIT/.github/workflows/ci.yml" <<'YAML'
jobs:
  build:
    steps:
      - uses: actions/checkout@v7
YAML
code=0
python3 "$STALE_AUDIT/scripts/check_workflow_pins.py" \
    >/dev/null 2>"$WORKDIR/stderr" || code=$?
if [ "$code" -ne 1 ]; then
    echo "--- check output ---" >&2
    cat "$WORKDIR/stderr" >&2
    fail "missing audit record: expected exit 1, got $code"
fi

# --- 6. A stale baseline entry (no workflow uses it) fails. ----------
STALE_WORKFLOWS="$WORKDIR/stale-baseline"
mkdir -p "$STALE_WORKFLOWS"
cat > "$STALE_WORKFLOWS/ci.yml" <<'YAML'
jobs:
  build:
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
YAML
# Baseline mentions refs the fixture does not use; the audit must
# still mention them (it does — it is the real report) so the only
# violation is staleness.
run_check "$STALE_WORKFLOWS" "$BASELINE" 1 "stale baseline entry"

# --- 7. A malformed baseline line fails hard. ------------------------
printf 'not-a-reference\n' > "$WORKDIR/bad_baseline.txt"
code=0
python3 "$CHECK" --workflows "$SHA_WORKFLOWS" \
    --baseline "$WORKDIR/bad_baseline.txt" >/dev/null 2>&1 || code=$?
if [ "$code" -ne 1 ]; then
    fail "malformed baseline: expected exit 1, got $code"
fi

echo "PASS: workflow pin checks behave as specified"
