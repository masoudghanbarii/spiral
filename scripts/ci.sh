#!/usr/bin/env bash
# ci.sh - the single entry point for Spiral's CI (ADR-0001, D14 and D16).
#
# The workflow runs this script, and so can anyone on their own machine:
#
#   scripts/ci.sh fast   quick checks: factory files, shell syntax, cargo fmt, cargo check
#   scripts/ci.sh full   everything: fast + clippy, tests, lockfile, script tests, pytest
#   scripts/ci.sh fix    apply rustfmt to the workspace (local helper, never run by a workflow)
#
# Pull requests run "full" once, scoped to what they touched (the GUI
# track and the script tests only run when their paths changed; unknown
# scopes and pushes run everything — checks fail open, never skip
# silently). Pushes to master run "fast".
#
# Owner-maintained and frozen for agents (ADR-0001, D11): do not weaken a check here.
set -uo pipefail

MODE="${1:-full}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:$PATH"
ARTIFACTS="${CI_ARTIFACTS:-$ROOT/.ci-artifacts}"
mkdir -p "$ARTIFACTS"

failed=()
ran=()

step() { # step <name> <command...>
  local name="$1"; shift
  echo
  echo "=== $name"
  ran+=("$name")
  if "$@"; then
    echo "--- ok: $name"
  else
    echo "--- FAILED: $name"
    failed+=("$name")
  fi
}

have_rust() { [ -f rust/Cargo.toml ]; }

# A Python >= 3.11 (tomllib). Prefers uv's managed 3.12, as on the self-hosted macOS runner.
py() {
  if command -v uv >/dev/null 2>&1; then
    uv run --quiet --no-project --python 3.12 "$@"
  else
    "$@"
  fi
}

# The paths a pull request changed (empty on pushes and anything without a
# PR context). Computed via the API with the workflow's base/head so the
# hosted-clone fallback never needs a deep fetch; an empty result means
# "unknown — run the scoped steps" (checks fail open, never skip silently).
touched_paths() {
  if [ -n "${GITHUB_BASE_REF:-}" ] && [ -n "${GITHUB_SHA:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ] && command -v gh >/dev/null 2>&1; then
    # A compare answer lists at most 300 files; a full page may be cut short,
    # so it counts as unknown.
    gh api "repos/$GITHUB_REPOSITORY/compare/${GITHUB_BASE_REF}...${GITHUB_SHA}" \
      --jq 'if (.files | length) < 300 then .files[] | .filename, (.previous_filename // empty) else empty end'
  fi
}

# What the GPUI checks depend on: its crate, the crates it builds on, the
# toolchain, the tokens and the snapshots.
GPUI_PATHS='^rust/crates/spiral-(gpui|app|core|exec|store)/|^rust/[^/]*$|^scripts/(gen_tokens|ci)|^design/|^docs/design/'

# True when the PR touched any path matching the given extended patterns;
# runs without a PR context answer yes (the pre-#3411 behavior).
touched_any() {
  local paths
  paths="$(touched_paths)" || return 0
  [ -n "$paths" ] || return 0
  grep -qE "$1" <<<"$paths"
}

check_factory_files() {
  py python3 - <<'PY'
import glob, sys, tomllib
bad = 0
for path in sorted(glob.glob("factory/**/*.toml", recursive=True)):
    try:
        with open(path, "rb") as fh:
            tomllib.load(fh)
        print("ok   ", path)
    except Exception as exc:
        bad += 1
        print("ERROR", path, exc)
sys.exit(1 if bad else 0)
PY
}

check_shell_syntax() {
  local rc=0 f
  shopt -s nullglob
  for f in scripts/*.sh scripts/tests/*.sh; do
    bash -n "$f" || rc=1
  done
  shopt -u nullglob
  return $rc
}

need_cargo() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "cargo is not installed on this machine. See docs/runner-setup.md."
    return 1
  fi
  ( cd rust && rustc --version && cargo --version )
}

check_fmt() {
  if ( cd rust && cargo fmt --all --check ); then
    return 0
  fi
  # On a CI runner (a throwaway checkout), leave a patch behind as an artifact.
  # Never rewrite files in a developer's working tree here; that is what "fix" is for.
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    ( cd rust && cargo fmt --all ) && git diff -- rust > "$ARTIFACTS/rustfmt.patch"
    git checkout -- rust 2>/dev/null
  fi
  echo "Formatting differs. Run 'scripts/ci.sh fix', or apply the rustfmt.patch CI artifact with 'git apply'."
  return 1
}

check_cargo_check() { ( cd rust && cargo check --workspace --all-targets ); }
check_clippy() { ( cd rust && cargo clippy --workspace --all-targets -- -D warnings ); }
check_tests() { ( cd rust && cargo test --workspace ); }

have_gpui() { [ -f rust/crates/spiral-gpui/Cargo.toml ]; }
check_snapshot() {
  # The headless renderer is Metal on macOS; elsewhere the check is skipped.
  if [ "$(uname -s)" != "Darwin" ]; then
    echo "snapshot diff skipped: needs macOS/Metal"
    return 0
  fi
  ( cd rust/crates/spiral-gpui \
      && cargo run -q --bin snapshot -- /tmp/spiral-gallery.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-gallery.actual.png ../../../docs/design/kite/snapshots/gallery.png 0.5 \
      && cargo run -q --bin snapshot -- title-bar /tmp/spiral-title-bar.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-title-bar.actual.png ../../../docs/design/kite/snapshots/title-bar.png 0.5 \
      && cargo run -q --bin snapshot -- title-bar-stream /tmp/spiral-title-bar-stream.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-title-bar-stream.actual.png ../../../docs/design/kite/snapshots/title-bar-stream.png 0.5 \
      && cargo run -q --bin snapshot -- tabs-panel /tmp/spiral-tabs-panel.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-tabs-panel.actual.png ../../../docs/design/kite/snapshots/tabs-panel.png 0.5 \
      && cargo run -q --bin snapshot -- fleet-sidebar /tmp/spiral-fleet-sidebar.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-fleet-sidebar.actual.png ../../../docs/design/kite/snapshots/fleet-sidebar.png 0.5 \
      && cargo run -q --bin snapshot -- three-zone /tmp/spiral-three-zone.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-three-zone.actual.png ../../../docs/design/kite/snapshots/three-zone.png 0.5 \
      && cargo run -q --bin snapshot -- command-palette /tmp/spiral-command-palette.actual.png \
      && cargo run -q --bin snapshot_diff -- /tmp/spiral-command-palette.actual.png ../../../docs/design/kite/snapshots/command-palette.png 0.5 )
}
check_tokens() {
  python3 scripts/gen_tokens.py --check || return 1
  python3 scripts/gen_tokens.py --audit-hex || return 1
  ( cd rust/crates/spiral-gpui && cargo fmt --all --check )
}
check_gpui() { ( cd rust/crates/spiral-gpui && cargo check --all-targets ); }
check_gpui_clippy() { ( cd rust/crates/spiral-gpui && cargo clippy --all-targets -- -D warnings ); }
check_gpui_tests() { ( cd rust/crates/spiral-gpui && cargo test ); }
check_gpui_lockfile() {
  [ -f rust/crates/spiral-gpui/Cargo.lock ] || {
    echo "rust/crates/spiral-gpui/Cargo.lock is not committed."
    return 1
  }
  git ls-files --error-unmatch rust/crates/spiral-gpui/Cargo.lock >/dev/null 2>&1 || {
    echo "rust/crates/spiral-gpui/Cargo.lock is not committed."
    return 1
  }
}

check_factory_cli() { ( cd rust && cargo run --quiet -p spiral-cli -- factory check --root .. ); }

check_lockfile() {
  [ -f rust/Cargo.lock ] && cp rust/Cargo.lock "$ARTIFACTS/Cargo.lock"
  if ! git ls-files --error-unmatch rust/Cargo.lock >/dev/null 2>&1; then
    echo "rust/Cargo.lock is not committed. Commit the generated file (also in the CI artifacts)."
    return 1
  fi
  if ! git diff --exit-code -- rust/Cargo.lock; then
    echo "rust/Cargo.lock is out of date. Commit the regenerated file (also in the CI artifacts)."
    return 1
  fi
}

check_script_tests() {
  local rc=0 t
  shopt -s nullglob
  for t in scripts/tests/*_test.sh; do
    echo "--- $t"
    bash "$t" || rc=1
  done
  shopt -u nullglob
  return $rc
}

check_feature_records() {
  local rc=0
  py python3 scripts/check_feature_record.py --self-test || rc=1
  py python3 scripts/check_feature_record.py || rc=1
  py python3 scripts/gen_capabilities.py --check || rc=1
  py python3 scripts/feature_records.py stats || rc=1
  return $rc
}

check_pytest() {
  if command -v uv >/dev/null 2>&1; then
    uv run --quiet --no-project --python 3.12 --with pytest python -m pytest tests -x -q
  else
    python3 -m pip install --quiet pytest && python3 -m pytest tests -x -q
  fi
}

run_fast() {
  step "factory files parse" check_factory_files
  step "shell syntax" check_shell_syntax
  step "feature records" check_feature_records
  if have_rust; then
    step "rust toolchain" need_cargo
    if command -v cargo >/dev/null 2>&1; then
      step "cargo fmt" check_fmt
      step "cargo check" check_cargo_check
      if have_gpui && touched_any "$GPUI_PATHS"; then
        step "design tokens" check_tokens
        step "gpui check" check_gpui
      fi
    fi
  else
    echo "No rust/Cargo.toml in this tree. Skipping Rust checks."
  fi
}

run_full() {
  run_fast
  if have_rust && command -v cargo >/dev/null 2>&1; then
    # clippy carries every rustc error cargo check would print as well, so
    # the duplicate pass is dropped from full (fast keeps its check: it is
    # the one compile gate on master pushes).
    step "cargo clippy" check_clippy
    step "cargo test" check_tests
    step "lockfile committed and current" check_lockfile
    if have_gpui && touched_any "$GPUI_PATHS"; then
      step "gpui clippy" check_gpui_clippy
      step "gpui tests" check_gpui_tests
      step "gpui lockfile" check_gpui_lockfile
      step "gallery snapshot" check_snapshot
    fi
    if [ -f rust/crates/spiral-core/src/factory.rs ]; then
      step "factory definition check" check_factory_cli
    fi
  fi
  if touched_any "^scripts/|^tests/"; then
    step "script tests" check_script_tests
  fi
  if ls tests/test_*.py >/dev/null 2>&1; then
    step "pytest" check_pytest
  fi
}

# ── Shard modes (docs/adr/0003-ci-throughput.md, 2026-12-25) ────────────────
# The workflow splits the pull-request "full" run into three PARALLEL jobs so
# two (or more) runners can work on one PR at once. Every step below is the
# SAME function `full` runs — the shard union is exactly `full`; nothing is
# weakened (D14/D16) and each shard still reports every step it runs.
run_lint() { # no compile steps: parse/format/token checks only
  step "factory files parse" check_factory_files
  step "shell syntax" check_shell_syntax
  step "feature records" check_feature_records
  if have_rust && command -v cargo >/dev/null 2>&1; then
    step "cargo fmt" check_fmt
    if have_gpui; then
      step "design tokens" check_tokens
    fi
  fi
}

run_cargo() { # compile-level checks
  if have_rust && command -v cargo >/dev/null 2>&1; then
    step "rust toolchain" need_cargo
    step "cargo check" check_cargo_check
    if have_gpui; then
      step "gpui check" check_gpui
    fi
    step "cargo clippy" check_clippy
    if have_gpui; then
      step "gpui clippy" check_gpui_clippy
    fi
    step "lockfile committed and current" check_lockfile
    if have_gpui; then
      step "gpui lockfile" check_gpui_lockfile
    fi
    if [ -f rust/crates/spiral-core/src/factory.rs ]; then
      step "factory definition check" check_factory_cli
    fi
  else
    echo "No cargo in this tree. Compile shard has nothing to run."
  fi
}

run_tests() { # tests only
  if have_rust && command -v cargo >/dev/null 2>&1; then
    step "rust toolchain" need_cargo
    step "cargo test" check_tests
    if have_gpui; then
      step "gpui tests" check_gpui_tests
    fi
  fi
  step "script tests" check_script_tests
  if ls tests/test_*.py >/dev/null 2>&1; then
    step "pytest" check_pytest
  fi
}

case "$MODE" in
  fast) run_fast ;;
  full) run_full ;;
  lint) run_lint ;;
  cargo) run_cargo ;;
  tests) run_tests ;;
  fix)
    have_rust || { echo "no rust/Cargo.toml"; exit 2; }
    ( cd rust && cargo fmt --all )
    exit $?
    ;;
  *) echo "usage: scripts/ci.sh [fast|full|lint|cargo|tests|fix]" >&2; exit 2 ;;
esac

echo
echo "=== summary ($MODE): ${#ran[@]} step(s), ${#failed[@]} failed"
if [ "${#failed[@]}" -gt 0 ]; then
  for name in "${failed[@]}"; do echo "FAILED: $name"; done
  exit 1
fi
echo "all green"
