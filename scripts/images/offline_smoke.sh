#!/usr/bin/env bash
# offline_smoke.sh — the baked runner image's offline smoke check
# (issue #197). The check runs against the baked SDK inside the built
# image, with networking disabled by the build's `run --network none`
# (the in-image run; the qualification contract requires it on every
# required architecture, and the fleet may re-run it at any time):
#
#   1. verify the image's own SDK stamp equals the exact pin,
#   2. load the SDK (the loader never resolves anything: every fetch
#      attempt the loader makes is appended to the fetch log instead —
#      the SPIRAL_SDK_OFFLINE contract — and, in-image, the network is
#      none either way, so a cheating loader fails outright),
#   3. run one trivial task,
#   4. emit the machine report line (the qualification gate's input):
#
#        arch=amd64 sdk=1.0.0 base=sha256:… fetches=0 checked_in_image=true outcome=loaded
#
# Exit 0 only on a loaded-with-zero-fetches run; every other exit is a
# failed qualification (fetch attempt, load failure, skipped check).
set -uo pipefail

die() { echo "offline_smoke: $1" >&2; exit 1; }

SDK_ROOT="" ARCH="" SDK_VERSION="" BASE_DIGEST="" DEPS_ROOT="" IN_IMAGE="false"

while [ $# -gt 0 ]; do
  case "$1" in
    --sdk-root)     SDK_ROOT="${2:-}"; shift 2 ;;
    --deps-root)    DEPS_ROOT="${2:-}"; shift 2 ;;
    --arch)         ARCH="${2:-}"; shift 2 ;;
    --sdk-version)  SDK_VERSION="${2:-}"; shift 2 ;;
    --base-digest)  BASE_DIGEST="${2:-}"; shift 2 ;;
    --in-image)     IN_IMAGE="true"; shift ;;
    --*)            die "unknown flag: $1" ;;
    *)              die "unexpected argument: $1" ;;
  esac
done
[ -n "$SDK_ROOT" ] || die "--sdk-root is required"
[ -n "$ARCH" ] || die "--arch is required"
[ -n "$SDK_VERSION" ] || die "--sdk-version is required"
[ -n "$BASE_DIGEST" ] || die "--base-digest is required"
DEPS_ROOT="${DEPS_ROOT:-$SDK_ROOT/deps}"

report() { # report <outcome> <fetches> — the gate's input line
  printf 'arch=%s sdk=%s base=%s fetches=%s checked_in_image=%s outcome=%s\n' \
    "$ARCH" "$SDK_VERSION" "$BASE_DIGEST" "$2" "$IN_IMAGE" "$1"
}

manifest_version() { # the SDK's own stamped version
  sed -n 's/^version=//p' "$SDK_ROOT/manifest.txt" 2>/dev/null | head -n1
}

finish() { # finish <outcome> <fetches> <load_rc> — report, then exit
  local outcome="$1" fetches="$2" rc="$3"
  report "$outcome" "$fetches"
  if [ "$rc" -ne 0 ]; then exit 1; fi
  exit 0
}

# 1. The bake's own stamp must equal the pin exactly (issue #197: an
#    exact SDK pin, never a range or a minor tag). A drifted stamp is
#    a bake error: the load never started.
[ -f "$SDK_ROOT/manifest.txt" ] || { echo "offline_smoke: no SDK manifest in $SDK_ROOT" >&2; finish load_failed 0 1; }
stamped="$(manifest_version)"
case "$stamped" in
  "$SDK_VERSION") ;;
  *) echo "offline_smoke: the image stamps SDK '$stamped', the pin is '$SDK_VERSION'" >&2; finish load_failed 0 1 ;;
esac

# The dependency tree must be staged in the image: a load that needs
# network resolution is exactly what the check exists to catch.
[ -f "$DEPS_ROOT/manifest.txt" ] && [ -s "$DEPS_ROOT/manifest.txt" ] || {
  echo "offline_smoke: no dependency tree staged ('$DEPS_ROOT/manifest.txt' missing or empty)" >&2
  finish load_failed 0 1
}

# 2. Load the SDK with the offline contract armed: SPIRAL_SDK_OFFLINE
#    routes every fetch attempt to the log (the loader's contract).
#    Anything the loader still manages to attempt on the network, the
#    disabled network fails on its own, in-image.
entry="$SDK_ROOT/bin/sdk-entry"
[ -x "$entry" ] || { echo "offline_smoke: no SDK entry point at $entry" >&2; finish load_failed 0 1; }
export SPIRAL_SDK_OFFLINE=1
export SPIRAL_SDK_NAME="$(sed -n 's/^name=//p' "$SDK_ROOT/manifest.txt" | head -n1)"
export SPIRAL_SDK_VERSION="$SDK_VERSION"

log="${TMPDIR:-/tmp}/spiral-sdk-fetches.$$"
rm -f "$log"
export SPIRAL_SDK_FETCH_LOG="$log"

"$entry" load
load_rc=$?
# 3. The trivial task.
if [ "$load_rc" -eq 0 ]; then
  "$entry" task
  load_rc=$?
fi

# 4. Any fetch attempt at all is the image's failure (issue #197):
#    the log's lines, one per attempt.
fetches=0
if [ -f "$log" ] && [ -s "$log" ]; then
  fetches=$(grep -c . "$log")
fi
rm -f "$log"

if [ "$fetches" -gt 0 ]; then
  echo "offline_smoke: $fetches fetch attempt(s) with networking disabled" >&2
  finish fetch_attempted "$fetches" 1
fi
if [ "$load_rc" -ne 0 ]; then
  echo "offline_smoke: the SDK did not load (exit $load_rc)" >&2
  finish load_failed 0 1
fi
finish loaded 0 0
