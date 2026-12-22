#!/usr/bin/env bash
# build_runner_image.sh — the runner image's build path (issue #197).
# One invocation stages the pinned SDK plus its dependency tree, renders
# the image definition (scripts/images/runner-image.dockerfile) from the
# pin file (scripts/images/sdk-pin.toml), builds the image when docker
# is available, and — always — runs the offline smoke check
# (scripts/images/offline_smoke.sh), in-image (with `--network none`)
# under docker, host-side otherwise. The build path cannot produce an
# unverified image: a build without its smoke check is a failed build.
#
# Artifacts land under --out (default .spiral-images):
#
#   sdk/… deps/… runner-image.dockerfile   the build context
#   <arch>.smoke          one report line, the qualification input
#   provenance.json       the resolved SDK version, the floating base
#                         tag and the base digest — the run-metadata
#                         pin (issue #197), the values a [fleet] image
#                         pin carries
#
# The pin contract enforced here mirrors spiral_core::runner_image: the
# base tag is a floating minor tag (`1.9`, never an exact patch), the
# SDK version is exact (`1.0.0`, never a range or a floating tag).
#
# No docker, no network: pass --sdk-source (the staged pinned SDK) and
# --base-digest (the base digest to record); the image is then
# host-checkable only, and the qualification gate
# (scripts/images/qualify_runner_image.sh) keeps it out of the fleet
# until the in-image checks have passed on every required architecture.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMAGES_DIR="$(dirname "$0")"

die() { echo "build_runner_image: $1" >&2; exit 1; }

PIN_FILE="" OUT="" ARCH="" DOCKER="auto" SDK_SOURCE="" BASE_DIGEST="" BASE_TAGS="" IMAGE_REF=""

usage() {
  printf '%s\n' \
    "usage: build_runner_image.sh [--pin <sdk-pin.toml>] [--out <dir>] [--arch <arch>]" \
    "          [--docker] [--no-docker] [--sdk-source <dir>] [--base-digest <digest>]" \
    "          [--base-tags <tag,tag,...>] [--image-ref <name>]" >&2
}

while [ $# -gt 0 ]; do
  case "$1" in
    --pin)         PIN_FILE="${2:-}"; shift 2 ;;
    --out)         OUT="${2:-}"; shift 2 ;;
    --arch)        ARCH="${2:-}"; shift 2 ;;
    --docker)      DOCKER="yes"; shift ;;
    --no-docker)   DOCKER="no"; shift ;;
    --sdk-source)  SDK_SOURCE="${2:-}"; shift 2 ;;
    --base-digest) BASE_DIGEST="${2:-}"; shift 2 ;;
    --base-tags)   BASE_TAGS="${2:-}"; shift 2 ;;
    --image-ref)   IMAGE_REF="${2:-}"; shift 2 ;;
    --help|-h)     usage; exit 0 ;;
    *)             usage; exit 2 ;;
  esac
done

[ -n "$ARCH" ] || die "--arch is required (the qualification contract tracks every architecture; issue #197)"
[ -n "$BASE_DIGEST" ] || die "--base-digest is required (the base digest the qualification recorded); a build without provenance is a failed build"

PIN_FILE="${PIN_FILE:-$IMAGES_DIR/sdk-pin.toml}"
[ -f "$PIN_FILE" ] || die "no pin file at $PIN_FILE"
OUT="${OUT:-$ROOT/.spiral-images}"
IMAGE_REF="${IMAGE_REF:-spiral/runner-sdk}"

# The pin, as the file spells it (a small TOML table of flat strings).
tag_value() { sed -n "s/^$1 *= *\"\\(.*\\)\"/\\1/p" "$PIN_FILE" | head -n1; }
BASE_REPOSITORY="$(tag_value base_repository)"
BASE_TAG="$(tag_value base_tag)"
SDK_NAME="$(tag_value sdk_name)"
SDK_VERSION="$(tag_value sdk_version)"
[ -n "$BASE_REPOSITORY" ] && [ -n "$BASE_TAG" ] && [ -n "$SDK_NAME" ] && [ -n "$SDK_VERSION" ] \
  || die "the pin file is incomplete (needs base_repository, base_tag, sdk_name, sdk_version)"

# The pin contract, in the same words spiral_core::runner_image uses:
# a floating minor base and an exact SDK version.
printf '%s' "$BASE_TAG" | grep -Eq '^[0-9]+\.[0-9]+$' \
  || die "the base tag '$BASE_TAG' is not a floating minor tag (MAJOR.MINOR, never an exact patch); issue #197"
printf '%s' "$SDK_VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
  || die "the SDK version '$SDK_VERSION' is not an exact MAJOR.MINOR.PATCH pin; issue #197"

# The floating minor tag resolves to the concrete patch the registry
# offers (issue #197: patch updates flow through the floating tag; the
# SDK version never moves). Without a tag list the floating tag is the
# recorded truth.
resolved_base_tag="$BASE_TAG"
if [ -n "$BASE_TAGS" ]; then
  resolved_base_tag="$(
    printf '%s\n' "$BASE_TAGS" | tr ',' '\n' \
      | grep -E "^${BASE_TAG}\.[0-9]+$" | sort -t. -k3 -n | tail -n1
  )"
  [ -n "$resolved_base_tag" ] \
    || die "no tag in the $BASE_TAG series among: $BASE_TAGS"
fi

# The staged SDK: the exact SDK the bake copies in. Its manifest must
# carry the pinned version (the bake refuses a drifted stamp) and its
# dependency tree a non-empty manifest (issue #197: staged locally, no
# run-start resolution).
if [ -z "$SDK_SOURCE" ]; then
  SDK_SOURCE="${SPIRAL_SDK_DIST:-$ROOT/dist/sdk}"
fi
[ -d "$SDK_SOURCE" ] || die "no staged SDK at $SDK_SOURCE — point --sdk-source (or SPIRAL_SDK_DIST) at the pinned SDK root"
stamped_version="$(sed -n 's/^version=//p' "$SDK_SOURCE/manifest.txt" 2>/dev/null | head -n1)"
[ -n "$stamped_version" ] || die "the staged SDK has no version stamp at $SDK_SOURCE/manifest.txt"
[ "$stamped_version" = "$SDK_VERSION" ] \
  || die "the staged SDK stamps '$stamped_version', the pin is '$SDK_VERSION'"
[ -f "$SDK_SOURCE/deps/manifest.txt" ] && [ -s "$SDK_SOURCE/deps/manifest.txt" ] \
  || die "the staged SDK has no dependency tree at $SDK_SOURCE/deps/manifest.txt (stage it locally; issue #197)"

# The build context: the staged SDK and deps, the rendered definition
# and the smoke check, exactly what the bake copies.
rm -rf "$OUT"
ctx="$OUT"
mkdir -p "$ctx/sdk/bin" "$ctx/deps" "$ctx/smoke"
cp "$SDK_SOURCE/manifest.txt" "$ctx/sdk/manifest.txt"
cp -R "$SDK_SOURCE/bin/." "$ctx/sdk/bin/"
cp -R "$SDK_SOURCE/deps/." "$ctx/deps/"
cp "$IMAGES_DIR/runner-image.dockerfile" "$ctx/runner-image.dockerfile"
cp "$IMAGES_DIR/offline_smoke.sh" "$ctx/smoke/offline_smoke.sh"
chmod +x "$ctx/smoke/offline_smoke.sh"

# Build + smoke. Under docker the build actually builds and the check
# actually runs inside the image with networking disabled (issue #197,
# `--network none`): those reports carry checked_in_image=true. Any
# other mode reports host-side (checked_in_image=false), and the
# qualification gate keeps such an image out of the fleet until the
# in-image runs have passed on every required architecture.
use_docker() {
  [ "$DOCKER" = "yes" ] && return 0
  [ "$DOCKER" = "no" ] && return 1
  command -v docker >/dev/null 2>&1
}

base_ref="$BASE_REPOSITORY:$BASE_TAG"
if use_docker; then
  image_tag="$IMAGE_REF:$SDK_VERSION-$ARCH"
  docker build \
    -f "$ctx/runner-image.dockerfile" \
    --build-arg "BASE_REF=$base_ref" \
    --build-arg "SDK_NAME=$SDK_NAME" \
    --build-arg "SDK_VERSION=$SDK_VERSION" \
    --platform "linux/$ARCH" \
    -t "$image_tag" "$ctx" \
    || die "the image build failed"
  docker run --rm --network none \
    "$image_tag" /opt/spiral/smoke/offline_smoke.sh \
      --sdk-root /opt/spiral/sdk \
      --deps-root /opt/spiral/sdk/deps \
      --sdk-version "$SDK_VERSION" \
      --base-digest "$BASE_DIGEST" \
      --arch "$ARCH" \
      --in-image \
    > "$OUT/$ARCH.smoke" \
    || die "the in-image offline smoke check failed (see $OUT/$ARCH.smoke)"
else
  # Host-side mode: the same check against the staged tree, honestly
  # labelled host-side — the qualification gate refuses host-side
  # reports (issue #197: only the in-image run counts).
  bash "$IMAGES_DIR/offline_smoke.sh" \
      --sdk-root "$ctx/sdk" \
      --deps-root "$ctx/deps" \
      --sdk-version "$SDK_VERSION" \
      --base-digest "$BASE_DIGEST" \
      --arch "$ARCH" \
    > "$OUT/$ARCH.smoke" \
    || die "the host-side smoke check failed (see $OUT/$ARCH.smoke)"
fi

# The run-metadata pin (issue #197): the resolved SDK version and the
# base digest, what a `[fleet]` image pin carries and run metadata
# records.
cat > "$OUT/provenance.json" <<JSON
{
  "image": "$IMAGE_REF",
  "arch": "$ARCH",
  "sdk_name": "$SDK_NAME",
  "sdk_version": "$SDK_VERSION",
  "base_repository": "$BASE_REPOSITORY",
  "base_tag": "$BASE_TAG",
  "resolved_base_tag": "$resolved_base_tag",
  "base_digest": "$BASE_DIGEST"
}
JSON
echo "build_runner_image: ok arch=$ARCH sdk=$SDK_VERSION base=$BASE_TAG resolved=$resolved_base_tag digest=$BASE_DIGEST"
