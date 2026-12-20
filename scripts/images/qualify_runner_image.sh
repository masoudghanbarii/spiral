#!/usr/bin/env bash
# qualify_runner_image.sh — the hosted-fleet qualification gate (issue
# #197). It reads the smoke reports a build produced
# (.spiral-images/<arch>.smoke), applies the qualification contract and
# writes qualification.json, then exits 0 only for an eligible image:
#
#   * every required architecture (amd64, arm64) must carry a smoke
#     report — an amd64-only report leaves arm64 "unverified" and the
#     image out of the fleet, however healthy amd64 looks;
#   * every report must be the IN-IMAGE run (checked_in_image=true): a
#     host-side or skipped check proves nothing about the image;
#   * the outcome must be `loaded` with `fetches=0` — any fetch attempt
#     with networking disabled, or any load failure, fails the image;
#   * an absent report is the contract's worst verdict: an image that
#     skips the in-image check is never fleet-eligible.
#
# The contract is defined by spiral_core::runner_image (the summary
# shape there, `ImageQualification::to_summary`, is exactly what this
# script renders); this script is the executable form.
#
# usage: qualify_runner_image.sh --reports <dir> [--required amd64,arm64] [--out <file>]
set -uo pipefail

die() { echo "qualify_runner_image: $1" >&2; exit 1; }

REPORTS="" REQUIRED="amd64,arm64" OUT=""

while [ $# -gt 0 ]; do
  case "$1" in
    --reports)  REPORTS="${2:-}"; shift 2 ;;
    --required) REQUIRED="${2:-}"; shift 2 ;;
    --out)      OUT="${2:-}"; shift 2 ;;
    --*)        die "unknown flag: $1" ;;
    *)          die "unexpected argument: $1" ;;
  esac
done
[ -n "$REPORTS" ] && [ -d "$REPORTS" ] || die "a --reports directory with <arch>.smoke lines is required"
OUT="${OUT:-$REPORTS/qualification.json}"

# One arch's report, or nothing: the report line the build wrote.
read_report() { # read_report <arch>
  local f="$REPORTS/$1.smoke"
  if [ -f "$f" ]; then
    head -n1 "$f"
  else
    printf ''
  fi
}

field() { # field <line> <key>
  local value
  value="$(printf '%s\n' "$1" | tr ' ' '\n' | grep "^$2=" | head -n1 | cut -d= -f2-)"
  printf '%s' "$value"
}

push_reason() { # push_reason <reason>
  local reason
  reason="$(printf '%s' "$1" | sed 's/"/\\"/g')"
  if [ "$reasons_json" = "[]" ]; then
    reasons_json="[\"$reason\"]"
  else
    reasons_json="${reasons_json%\]}, \"$reason\"]"
  fi
}

arch_json_entries=""
reasons_json="[]"
eligible="true"

# Every required arch tracked, every report the contract's shape.
IFS=',' read -r -a required_list <<< "$REQUIRED"
for arch in "${required_list[@]}"; do
  report="$(read_report "$arch")"
  if [ -z "$report" ]; then
    # No report at all: the worst verdict — the check never ran, the
    # arch is tracked as unverified and the image cannot be eligible.
    push_reason "$arch: unverified — no in-image offline smoke report; the qualification contract requires the check on every required architecture"
    eligible="false"
    if [ -n "$arch_json_entries" ]; then
      arch_json_entries="$arch_json_entries,\"$arch\":{\"status\":\"unverified\"}"
    else
      arch_json_entries="\"$arch\":{\"status\":\"unverified\"}"
    fi
    continue
  fi
  outcome="$(field "$report" outcome)"
  fetches="$(field "$report" fetches)"
  in_image="$(field "$report" checked_in_image)"
  reason=""
  if [ "$outcome" = "loaded" ] && [ "$fetches" = "0" ] && [ "$in_image" = "true" ]; then
    entry="{\"status\":\"verified\",\"outcome\":\"loaded\",\"fetches\":0,\"checked_in_image\":true}"
  else
    case "$outcome" in
      loaded)
        if [ "$in_image" != "true" ]; then
          reason="the smoke check ran outside the built image (host-side); the qualification contract requires the in-image run"
        elif [ "$fetches" != "0" ]; then
          reason="the offline check recorded $fetches fetch attempt(s)"
        else
          reason="the smoke report's load verdict is inconsistent"
        fi
        ;;
      skipped) reason="the in-image smoke check was skipped" ;;
      fetch_attempted) reason="the offline check recorded a fetch attempt" ;;
      load_failed) reason="the SDK did not load in the image" ;;
      *) reason="the smoke report does not name a known outcome" ;;
    esac
    entry="{\"status\":\"failed\",\"reason\":\"$(printf '%s' "$reason" | sed 's/"/\\"/g')\"}"
    push_reason "$arch: $reason"
    eligible="false"
  fi
  if [ -n "$arch_json_entries" ]; then
    arch_json_entries="$arch_json_entries,\"$arch\":$entry"
  else
    arch_json_entries="\"$arch\":$entry"
  fi
done
unset IFS

required_json="$(printf '%s\n' "$REQUIRED" | tr ',' '\n' | awk 'BEGIN{printf ""} NR>1{printf ", "} {printf "\"%s\"", $0}')"

cat > "$OUT" <<JSON
{
  "eligible": $eligible,
  "required_arches": [$required_json],
  "arches": {$arch_json_entries},
  "reasons": $reasons_json
}
JSON

if [ "$eligible" = "true" ]; then
  echo "qualify_runner_image: the image is fleet-eligible" >&2
  exit 0
fi
echo "qualify_runner_image: the image is NOT fleet-eligible (see $OUT)" >&2
exit 1
