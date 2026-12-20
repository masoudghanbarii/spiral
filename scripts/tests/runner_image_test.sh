#!/usr/bin/env bash
# runner_image_test.sh — the runner-image build path and hosted-fleet
# qualification gate (issue #197), end to end with no docker and no
# network:
#
#   * the build stages the pinned SDK and its dependency tree,
#     records the resolved SDK version and the base digest in
#     provenance, and labels a host-side (no-docker) smoke report
#     honestly (checked_in_image=false);
#   * the floating minor base tag resolves to the newest offered
#     patch while the SDK version never moves (pitfall 2);
#   * the pin contract refuses an exact-patch base tag and a
#     non-exact SDK version;
#   * the offline smoke check fails the build on a fetch attempt and
#     on a load failure, and passes a clean load;
#   * the qualification gate refuses an amd64-only report (arm64
#     stays unverified; pitfall 1), refuses a host-side/absent check
#     (pitfall 3), and accepts an image whose in-image offline check
#     passed clean on every required architecture.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() { echo "FAIL: $1" >&2; exit 1; }

IMAGES="$ROOT/scripts/images"
DIGEST="sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

# A fixture SDK: the loader contract the image enforces — load, task,
# fetch attempts logged instead of performed (SPIRAL_SDK_OFFLINE).
fixture_sdk() { # fixture_sdk <dir>
  mkdir -p "$1/bin" "$1/deps"
  printf 'name=spiral-runner-sdk\nversion=1.0.0\n' > "$1/manifest.txt"
  printf 'sha256:x1  deps/tree-a\nsha256:x2  deps/tree-b\n' > "$1/deps/manifest.txt"
  cat > "$1/bin/sdk-entry" <<'ENTRY'
#!/usr/bin/env bash
set -u
[ "${SIMULATE_LOAD_FAIL:-}" = "1" ] && exit 3
if [ "${SIMULATE_FETCH:-}" = "1" ] && [ -n "${SPIRAL_SDK_FETCH_LOG:-}" ]; then
  echo "attempt:registry.example/sdk" >> "$SPIRAL_SDK_FETCH_LOG"
fi
case "${1:-}" in
  load|task) exit 0 ;;
  *) exit 2 ;;
esac
ENTRY
  chmod +x "$1/bin/sdk-entry"
}

fixture_sdk "$work/sdk"

build_err="$work/build.err"

# build_ok <out> [extra build args...] — the host-side (no-docker)
# build; its stderr lands in $build_err for the caller's greps.
build_ok() { # build_ok <out> [args...]
  bash "$IMAGES/build_runner_image.sh" --out "$1" --arch amd64 --no-docker \
    --sdk-source "$work/sdk" --base-digest "$DIGEST" "${@:2}" \
    >/dev/null 2>"$build_err"
}

sdk_in() { sed -n 's/.*"sdk_version": *"\([^"]*\)".*/\1/p' "$1/provenance.json" | head -n1; }
digest_in() { sed -n 's/.*"base_digest": *"\([^"]*\)".*/\1/p' "$1/provenance.json" | head -n1; }
tag_in() { sed -n 's/.*"resolved_base_tag": *"\([^"]*\)".*/\1/p' "$1/provenance.json" | head -n1; }
pin_tag_in() { sed -n 's/.*"base_tag": *"\([^"]*\)".*/\1/p' "$1/provenance.json" | head -n1; }

# 1. The build stages the tree, records the provenance, and runs the
#    check (host-side without docker: honestly labelled, ineligible).
out="$work/out"
build_ok "$out" || fail "a clean build failed: $(cat "$build_err")"
[ -d "$out/deps" ] && [ -s "$out/deps/manifest.txt" ] \
  || fail "the build did not stage the dependency tree locally (issue #197)"
grep -q "name=spiral-runner-sdk" "$out/sdk/manifest.txt" \
  || fail "the build did not stage the pinned SDK"
grep -q 'BASE_REF' "$out/runner-image.dockerfile" \
  || fail "the rendered definition is not the pinned base"
[ "$(sdk_in "$out")" = "1.0.0" ] || fail "provenance does not record the exact SDK pin"
[ "$(digest_in "$out")" = "$DIGEST" ] || fail "provenance does not record the base digest"
grep -q "checked_in_image=false" "$out/amd64.smoke" \
  || fail "a host-side smoke report is not labelled host-side"

# 2. Pitfall 2: the floating minor tag resolves to the newest offered
#    patch, and the resolution moves when a security patch lands —
#    while the floating pin and the SDK version stay exactly put.
build_ok "$work/r1" --base-tags "1.9.16,1.9.17" \
  || fail "the build refused a resolvable floating tag: $(cat "$build_err")"
[ "$(tag_in "$work/r1")" = "1.9.17" ] \
  || fail "the floating tag did not resolve to the offered patch: $(tag_in "$work/r1")"
build_ok "$work/r2" --base-tags "1.9.16,1.9.17,1.9.18" \
  || fail "the build refused the tags after the security patch"
[ "$(tag_in "$work/r2")" = "1.9.18" ] \
  || fail "the patch update did not move the resolved tag: $(tag_in "$work/r2")"
[ "$(pin_tag_in "$work/r2")" = "1.9" ] \
  || fail "the floating pin itself moved with the patch update"
[ "$(sdk_in "$work/r2")" = "1.0.0" ] \
  || fail "the SDK version moved with a base patch update: $(sdk_in "$work/r2")"

# 3. The pin contract: an exact patch base and a floating SDK version
#    are refused outright by the build path.
broken_pin() { # broken_pin <key> <new-value> <dest-pin-file>
  sed "s/$1 = \"[^\"]*\"/$1 = \"$2\"/" "$IMAGES/sdk-pin.toml" > "$3"
}

out_bad="$work/bad"
broken_pin base_tag 1.9.17 "$work/pin-patchbase.toml"
build_ok "$out_bad" --pin "$work/pin-patchbase.toml" >/dev/null 2>&1 \
  && fail "the build accepted an exact patch base tag (the over-pinning pitfall)"
grep -q "never an exact patch\|floating minor" "$build_err" \
  || fail "the exact-patch refusal does not name the contract: $(cat "$build_err")"

broken_pin sdk_version 1.0 "$work/pin-float-sdk.toml"
build_ok "$out_bad" --pin "$work/pin-float-sdk.toml" >/dev/null 2>&1 \
  && fail "the build accepted a floating SDK version (the SDK stays exactly pinned)"
grep -q "exact MAJOR.MINOR.PATCH" "$build_err" \
  || fail "the SDK version refusal does not name the contract: $(cat "$build_err")"

broken_pin sdk_version 1.0.1 "$work/pin-wrong-sdk.toml"
build_ok "$out_bad" --pin "$work/pin-wrong-sdk.toml" >/dev/null 2>&1 \
  && fail "the build accepted a drifted SDK stamp"
grep -q "the staged SDK stamps" "$build_err" \
  || fail "the drifted-stamp refusal does not name the mismatch: $(cat "$build_err")"

# 4. The smoke check: a clean load passes; a fetch attempt with
#    networking disabled and a load failure each fail the build, and
#    the persisted report names the outcome either way.
build_ok "$work/smoke-ok" \
  || fail "a clean host-side build failed: $(cat "$build_err")"
grep -q "outcome=loaded" "$work/smoke-ok/amd64.smoke" \
  || fail "a clean load is not reported loaded: $(cat "$work/smoke-ok/amd64.smoke")"

SIMULATE_FETCH=1 build_ok "$work/smoke-fetch" \
  && fail "the build shipped an image whose offline check recorded a fetch attempt"
grep -q "outcome=fetch_attempted" "$work/smoke-fetch/amd64.smoke" \
  || fail "a fetch attempt with networking disabled is not reported as one: $(cat "$work/smoke-fetch/amd64.smoke")"

SIMULATE_LOAD_FAIL=1 build_ok "$work/smoke-loadfail" \
  && fail "the build shipped an image whose SDK did not load"
grep -q "outcome=load_failed" "$work/smoke-loadfail/amd64.smoke" \
  || fail "a load failure is not reported as one: $(cat "$work/smoke-loadfail/amd64.smoke")"

# 5. Pitfall 1: an amd64-only report leaves arm64 untracked, and the
#    gate refuses the image.
in_image_amd64() { printf 'arch=amd64 sdk=1.0.0 base=%s fetches=0 checked_in_image=true outcome=loaded\n' "$DIGEST"; }
in_image_arm64() { printf 'arch=arm64 sdk=1.0.0 base=%s fetches=0 checked_in_image=true outcome=loaded\n' "$DIGEST"; }

mkdir -p "$work/amd64only"
in_image_amd64 > "$work/amd64only/amd64.smoke"
bash "$IMAGES/qualify_runner_image.sh" --reports "$work/amd64only" \
  > "$work/amd64only/qualification.json" 2>"/dev/null" \
  && fail "the gate passed an amd64-only qualification"
grep -q '"arm64":{"status":"unverified"}' "$work/amd64only/qualification.json" \
  || fail "the qualification does not track arm64 as unverified: $(cat "$work/amd64only/qualification.json")"
grep -q '"eligible": false' "$work/amd64only/qualification.json" \
  || fail "the amd64-only qualification is marked eligible"

# 6. Pitfall 3: a skipped or absent in-image check is never eligible.
mkdir -p "$work/hostside"
in_image_amd64 | sed 's/checked_in_image=true/checked_in_image=false/' > "$work/hostside/amd64.smoke"
in_image_arm64 | sed 's/checked_in_image=true/checked_in_image=false/' > "$work/hostside/arm64.smoke"
bash "$IMAGES/qualify_runner_image.sh" --reports "$work/hostside" \
  > "$work/hostside/qualification.json" 2>/dev/null \
  && fail "the gate passed host-side checks (the contract requires the in-image run)"
grep -q "outside the built image" "$work/hostside/qualification.json" \
  || fail "the refusal does not name the in-image requirement: $(cat "$work/hostside/qualification.json")"

mkdir -p "$work/skipped"
in_image_amd64 > "$work/skipped/amd64.smoke"
bash "$IMAGES/qualify_runner_image.sh" --reports "$work/skipped" \
  > "$work/skipped/qualification.json" 2>/dev/null \
  && fail "the gate passed a qualification with an absent report"
grep -q "unverified" "$work/skipped/qualification.json" \
  || fail "an absent report is not tracked unverified: $(cat "$work/skipped/qualification.json")"

mkdir -p "$work/fetch"
in_image_amd64 > "$work/fetch/amd64.smoke"
printf 'arch=arm64 sdk=1.0.0 base=%s fetches=2 checked_in_image=true outcome=fetch_attempted\n' "$DIGEST" \
  > "$work/fetch/arm64.smoke"
bash "$IMAGES/qualify_runner_image.sh" --reports "$work/fetch" \
  > "$work/fetch/qualification.json" 2>/dev/null \
  && fail "the gate passed an image whose offline check recorded fetch attempts"
grep -q "fetch attempt" "$work/fetch/qualification.json" \
  || fail "the fetch-attempt refusal does not name the reason: $(cat "$work/fetch/qualification.json")"

# 7. The contract's pass: in-image, loaded, zero fetches, every
#    required architecture.
mkdir -p "$work/eligible"
in_image_amd64 > "$work/eligible/amd64.smoke"
in_image_arm64 > "$work/eligible/arm64.smoke"
bash "$IMAGES/qualify_runner_image.sh" --reports "$work/eligible" \
  > "$work/eligible/qualification.json" 2>/dev/null \
  || fail "the gate refused a fully qualified image: $(cat "$work/eligible/qualification.json")"
grep -q '"eligible": true' "$work/eligible/qualification.json" \
  || fail "the fully qualified image is not marked eligible: $(cat "$work/eligible/qualification.json")"

echo "runner_image_test: ok"
