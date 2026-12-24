#!/usr/bin/env bash
# log_export_test.sh — the host log export's artifact-level contract
# (issue #194), with no docker and no network:
#
#   * the runner image stages the dedicated ops-agent config BEFORE
#     the SDK/runner copies — provisioning sets the logging agent up
#     first, so early boot output is captured (pitfall 2);
#   * the config renders exactly three pipelines, every one writing
#     to the log scope;
#   * the system journal pipeline is FILTERED — the unit allowlist
#     plus the kernel-OOM and reboot/shutdown records — and no
#     unfiltered export path exists anywhere (pitfall 4);
#   * the config carries the honest retention note: UNVERIFIED, never
#     a survival claim that nothing observed (pitfall 6);
#   * the six pitfall regression tests the issue requires exist in
#     spiral_core::runner_log (source-level pins, checked even where
#     cargo does not run);
#   * the scope naming rule holds: Spiral-owned, derived from the
#     runner host, never a secret.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

fail() { echo "FAIL: $1" >&2; exit 1; }

IMAGES="$ROOT/scripts/images"
DOCKERFILE="$IMAGES/runner-image.dockerfile"
CONFIG="$IMAGES/log-export.toml"
MODULE="$ROOT/rust/crates/spiral-core/src/runner_log.rs"

# ---------------------------------------------------------------- files
[ -f "$DOCKERFILE" ] || fail "the runner-image dockerfile is missing"
[ -f "$CONFIG" ] || fail "scripts/images/log-export.toml is missing"
[ -f "$MODULE" ] || fail "spiral_core::runner_log is missing"

# ------------------------------------------------- pitfall 2: the order
# The ops-agent config is staged BEFORE any runner binary bit: the
# logging agent is set up first in provisioning, so the early boot
# sequence — exactly what explains why a runner never came up — is
# captured.
log_line="$(grep -n 'COPY log-export.toml' "$DOCKERFILE" | cut -d: -f1)"
sdk_line="$(grep -n 'COPY sdk/' "$DOCKERFILE" | cut -d: -f1)"
[ -n "$log_line" ] || fail "the dockerfile never stages the ops-agent config"
[ -n "$sdk_line" ] || fail "the dockerfile never stages the runner SDK"
[ "$log_line" -lt "$sdk_line" ] ||
  fail "the ops-agent config must be staged BEFORE the SDK copy (pitfall 2)"
deps_line="$(grep -n 'COPY deps/' "$DOCKERFILE" | cut -d: -f1)"
[ -n "$deps_line" ] && [ "$log_line" -lt "$deps_line" ] ||
  fail "the ops-agent config must also precede the dependency-tree copy"

# --------------------------------------------- pitfall 4: the filtering
# The dedicated config renders exactly three pipelines, and the system
# journal pipeline carries its filter — the unit allowlist plus the
# kernel-OOM and reboot/shutdown records. No unfiltered journal export
# exists.
pipelines="$(grep -c '^\[\[pipeline\]\]' "$CONFIG")"
[ "$pipelines" -eq 3 ] || fail "the config must render exactly 3 pipelines, got $pipelines"
for named in runner_service system_journal boot_provisioning; do
  grep -q "name = \"$named\"" "$CONFIG" ||
    fail "the config is missing the $named pipeline"
done
[ "$(grep -c 'destination = "{scope}"' "$CONFIG")" -eq 3 ] ||
  fail "every pipeline must write to the Spiral-owned log scope"
[ "$(grep -c '^filter_units = ' "$CONFIG")" -ge 3 ] ||
  fail "the journal pipeline must carry its unit allowlist (pitfall 4)"
grep -q '^filter_kernel = ' "$CONFIG" ||
  fail "the journal pipeline must keep the kernel-OOM records (pitfall 4)"
grep -q '^filter_lifecycle = ' "$CONFIG" ||
  fail "the journal pipeline must keep the reboot/shutdown records (pitfall 4)"
grep -q 'Out of memory' "$CONFIG" ||
  fail "the kernel filter must name the OOM kill events"
# The runner-relevant units, never the whole journal:
for unit in spiral-runner.service spiral-intake.service spiral-provisioner.service; do
  grep -q "filter_units = \"$unit\"" "$CONFIG" ||
    fail "the journal allowlist must include $unit"
done

# ------------------------------------------------ pitfall 6: retention
# The honest retention note: unverified until a verification pass
# observes survival across BOTH a host reboot and a host deletion.
grep -q 'Retention: UNVERIFIED' "$CONFIG" ||
  fail "the config must carry the UNVERIFIED retention note (pitfall 6)"
grep -qi 'reboot' "$CONFIG" && grep -qi 'deletion' "$CONFIG" ||
  fail "the retention note must name both observations it has not made"

# ------------------------------- the six pitfall regression tests exist
# The issue requires one regression test per pitfall; these are the
# source-level pins (the Rust suite runs them under cargo).
for test_name in \
  a_logging_setup_failure_never_aborts_or_delays_the_installation \
  the_install_plan_puts_the_logging_setup_first \
  enabling_without_a_service_account_is_refused_with_a_clear_error \
  the_agent_config_renders_three_filtered_pipelines_to_the_scope \
  the_shutdown_flush_is_best_effort_and_never_claims_guarantees \
  retention_is_unverified_until_a_pass_observes_both_survivals; do
  grep -q "fn $test_name" "$MODULE" ||
    fail "the runner_log regression test $test_name is missing"
done

# ----------------------------------------------------- the scope naming
# Spiral-owned, derived from the runner host, never a secret or a
# random id a post-mortem could not re-derive.
grep -q 'spiral-runner-logs' "$CONFIG" ||
  fail "the config's placeholder scope must follow the Spiral naming"
grep -q 'SPIRAL_LOG_EXPORT_KEY' "$CONFIG" ||
  fail "the config must name the credential environment, never a secret"

echo "ok: log export artifacts (issue #194)"
