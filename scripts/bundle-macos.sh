#!/usr/bin/env bash
# bundle-macos.sh - package the spiral-app binary as a plain macOS application
# bundle, signed ad hoc (ADR-0001, D15/D16; issue #32).
#
#   scripts/bundle-macos.sh <app-binary> <version> <out-dir>
#
# Builds <out-dir>/Spiral.app: Contents/MacOS/Spiral (mode 0755),
# Contents/Info.plist, and Contents/Resources/Spiral.icns assembled from
# docs/assets/spiral-logo.png with sips + iconutil when both tools exist
# (the icon step is skipped with a warning when they do not). When codesign
# exists the bundle is signed ad hoc (`--sign -`). The bundle path is the
# last line printed. The release workflow calls it (release.yml); it works
# from any working directory and takes the release tag vX.Y.Z as the version.
#
# Out of scope (ADR-0001): Developer ID signing, notarisation, disk images.
#
# Exits: 2 usage (missing argument, or the binary does not exist), 1
# everything else.
set -euo pipefail

usage() {
  echo "usage: bundle-macos.sh <app-binary> <version> <out-dir>" >&2
  exit 2
}

warn() {
  echo "bundle-macos: warning: $1" >&2
}

[ $# -eq 3 ] || usage
[ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] || usage
app_binary="$1"
version="${2#v}" # the release tag comes in as vX.Y.Z (ADR-0001 D16)
out_dir="$3"

if [ ! -f "$app_binary" ]; then
  echo "bundle-macos: no such binary: '$app_binary'" >&2
  usage
fi

# The repo root, resolved from the script's own location so the logo is
# found no matter the working directory the script is called from.
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/.." && pwd)"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# abs_dir <dir> - mkdir -p, then the directory's absolute path.
abs_dir() {
  mkdir -p "$1"
  (cd "$1" && pwd)
}

out_root="$(abs_dir "$out_dir")"
bundle="$out_root/Spiral.app"
contents="$bundle/Contents"
macos_dir="$contents/MacOS"
resources_dir="$contents/Resources"

# A re-bundle of the same out-dir replaces the previous bundle in place.
rm -rf "$bundle"
mkdir -p "$macos_dir" "$resources_dir"

cp "$app_binary" "$macos_dir/Spiral"
chmod 0755 "$macos_dir/Spiral"

cat > "$contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>CFBundleName</key>
    <string>Spiral</string>
    <key>CFBundleDisplayName</key>
    <string>Spiral</string>
    <key>CFBundleIdentifier</key>
    <string>io.spiral.app</string>
    <key>CFBundleExecutable</key>
    <string>Spiral</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>CFBundleIconFile</key>
    <string>Spiral</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSDesktopFolderUsageDescription</key>
    <string>Spiral looks in Desktop for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards.</string>
    <key>NSDocumentsFolderUsageDescription</key>
    <string>Spiral looks in Documents for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards.</string>
    <key>NSDownloadsFolderUsageDescription</key>
    <string>Spiral looks in Downloads for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards.</string>
  </dict>
</plist>
PLIST

# The app icon: an icns from docs/assets/spiral-logo.png, built with sips
# (resize) and iconutil (iconset -> icns). Both tools only exist on macOS;
# anywhere else the bundle ships without an icon and the build continues.
logo="$repo_root/docs/assets/spiral-logo.png"
if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  if [ -f "$logo" ]; then
    iconset="$tmp/Spiral.iconset"
    mkdir -p "$iconset"
    # sips -z <height> <width>; the @2x names carry the doubled size.
    for size in 16 32 128 256 512; do
      sips -z "$size" "$size" "$logo" --out "$iconset/icon_${size}x${size}.png" >/dev/null
      double=$((size * 2))
      sips -z "$double" "$double" "$logo" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$iconset" -o "$resources_dir/Spiral.icns"
  else
    warn "docs/assets/spiral-logo.png is missing; the bundle ships without an icon"
  fi
else
  warn "sips and/or iconutil are not installed; skipping the app icon"
fi

# Ad-hoc signing: no identity needed, satisfies local Gatekeeper-less runs.
# Developer ID signing and notarisation are out of scope (ADR-0001).
if command -v codesign >/dev/null 2>&1; then
  if ! codesign --force --deep --sign - "$bundle" >/dev/null 2>&1; then
    echo "bundle-macos: codesign failed" >&2
    exit 1
  fi
else
  warn "codesign is not installed; skipping the ad-hoc signature"
fi

printf '%s\n' "$bundle"
