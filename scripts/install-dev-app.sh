#!/usr/bin/env bash
# install-dev-app.sh - install the GPUI shell as "Spiral Dev.app", beside the
# released Spiral.app, which is never touched (issue #3783).
#
#   scripts/install-dev-app.sh [<app-binary> [<apps-dir>]]
#
# Without a binary it builds spiral-gpui in release mode. <apps-dir> is
# ~/Applications unless given. The bundle comes from bundle-macos.sh, under
# its own name and identifier, so macOS keeps the two apps apart. An
# earlier Spiral Dev.app is replaced; anything else in its place is left
# alone and the script fails. The app uses the installed `spiral` command.
#
# Exits: 2 when the binary does not exist, 1 everything else.
set -euo pipefail

identifier="io.spiral.gpui.dev"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"
binary="${1:-}"
apps_dir="${2:-$HOME/Applications}"

if [ -z "$binary" ]; then
  crate="$repo_root/rust/crates/spiral-gpui"
  (cd "$crate" && cargo build --release --locked --bin spiral-gpui)
  binary="${CARGO_TARGET_DIR:-$crate/target}/release/spiral-gpui"
fi
if [ ! -f "$binary" ]; then
  echo "install-dev-app: no such binary: '$binary'" >&2
  exit 2
fi

target="$apps_dir/Spiral Dev.app"
if [ -e "$target" ] &&
  [ "$(plutil -extract CFBundleIdentifier raw "$target/Contents/Info.plist" 2>/dev/null)" != "$identifier" ]; then
  echo "install-dev-app: '$target' is not a Spiral Dev bundle; leaving it alone" >&2
  exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
version="$(git -C "$repo_root" describe --tags --abbrev=0 2>/dev/null || echo v0.0.0)"
bundle="$(bash "$script_dir/bundle-macos.sh" "$binary" "$version" "$tmp" | tail -1)"
plist="$bundle/Contents/Info.plist"
plutil -replace CFBundleName -string "Spiral Dev" "$plist"
plutil -replace CFBundleDisplayName -string "Spiral Dev" "$plist"
plutil -replace CFBundleIdentifier -string "$identifier" "$plist"
# This shell has no --self-check to answer.
plutil -remove SpiralSelfCheck "$plist"
# The plist is part of the signature.
codesign --force --deep --sign - "$bundle"

mkdir -p "$apps_dir"
rm -rf "$target"
mv "$bundle" "$target"
printf '%s\n' "$target"
