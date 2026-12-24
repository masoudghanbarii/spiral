#!/usr/bin/env bash
# install_dev_app_test.sh - the script test of scripts/install-dev-app.sh
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
  echo "install_dev_app_test: skipped, needs macOS"
  exit 0
fi
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $1" >&2; exit 1; }
id_of() { plutil -extract CFBundleIdentifier raw "$1/Contents/Info.plist"; }

apps="$tmp/Applications"
mkdir -p "$apps/Spiral.app"
echo released > "$apps/Spiral.app/marker"
cp /usr/bin/true "$tmp/one"

bash "$ROOT/scripts/install-dev-app.sh" "$tmp/one" "$apps" >/dev/null 2>&1
dev="$apps/Spiral Dev.app"
[ "$(id_of "$dev")" = "io.spiral.gpui.dev" ] || fail "its own identifier"
codesign --verify --deep "$dev" || fail "a valid signature"
[ "$(cat "$apps/Spiral.app/marker")" = "released" ] || fail "Spiral.app is untouched"

# A second install replaces the first.
touch "$dev/old"
bash "$ROOT/scripts/install-dev-app.sh" "$tmp/one" "$apps" >/dev/null 2>&1
[ ! -e "$dev/old" ] || fail "an earlier install is replaced"

# Something else under that name stays.
plutil -replace CFBundleIdentifier -string "com.example.other" "$dev/Contents/Info.plist"
if bash "$ROOT/scripts/install-dev-app.sh" "$tmp/one" "$apps" >/dev/null 2>&1; then
  fail "a foreign bundle must stop the install"
fi
[ "$(id_of "$dev")" = "com.example.other" ] || fail "a foreign bundle is untouched"

code=0
bash "$ROOT/scripts/install-dev-app.sh" "$tmp/none" "$apps" >/dev/null 2>&1 || code=$?
[ "$code" -eq 2 ] || fail "a missing binary exits 2"
echo "PASS: install-dev-app behaves as specified"
