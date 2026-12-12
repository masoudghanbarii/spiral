#!/usr/bin/env bash
# bundle_macos_test.sh - the script test of scripts/bundle-macos.sh
# (issue #32, ADR-0001 D15/D16).
#
# Runs the bundler with a dummy executable in temporary directories and
# checks: the usage exit (2) for missing arguments and a missing binary, the
# bundle layout, the mode and executable bit of Contents/MacOS/Spiral, every
# Info.plist key (with the leading v stripped from the version), the
# bundle-path last line, and the conditional icon/signing steps. It passes
# on both macOS and Linux: where sips, iconutil or codesign are missing the
# icon and signing steps are skipped (and their warnings asserted).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

assert_eq() { # assert_eq <actual> <expected> <what>
  if [ "$1" != "$2" ]; then
    fail "$3: expected [$2], got [$1]"
  fi
}

assert_file() { # assert_file --exists|--missing <path> <what>
  local mode="$1" path="$2" what="$3"
  if [ "$mode" = "--exists" ] && [ ! -e "$path" ]; then
    fail "expected $path to exist ($what)"
  fi
  if [ "$mode" = "--missing" ] && [ -e "$path" ]; then
    fail "expected $path to be absent ($what)"
  fi
}

expect_exit() { # expect_exit <code> <what> <cmd...>
  local want="$1" what="$2" rc=0
  shift 2
  "$@" >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "$want" "$what (exit was $rc)"
}

# plist_value <plist> <key> - the value following <key> in the plist.
plist_value() {
  awk -v key="$2" '
    index($0, "<key>" key "</key>") {
      getline
      sub(/^[[:space:]]*/, "")
      sub(/<string>/, "")
      sub(/<\/string>.*/, "")
      sub(/<true\/>/, "true")
      print
      exit
    }
  ' "$1"
}

# perm_of <path> - the permission string from ls -ld (portable across the
# BSD stat of macOS and the GNU stat of Linux, whose formats differ).
perm_of() {
  ls -ld "$1" | awk '{print $1}'
}

have() { command -v "$1" >/dev/null 2>&1; }

# The dummy app binary: a real executable (a copy of /bin/echo works on
# macOS and Linux — codesign needs a Mach-O to sign the bundle with).
app_bin="$work/spiral-app-dummy"
cp /bin/echo "$app_bin"
chmod 0755 "$app_bin"

# -- 1. usage: exit 2 with a usage line on stderr -----------------------------

for argc in 0 1 2; do
  case "$argc" in
    0) expect_exit 2 "no arguments exits 2" "$ROOT/scripts/bundle-macos.sh" ;;
    1) expect_exit 2 "one argument exits 2" "$ROOT/scripts/bundle-macos.sh" "$app_bin" ;;
    2) expect_exit 2 "two arguments exits 2" "$ROOT/scripts/bundle-macos.sh" "$app_bin" v1.2.3 ;;
  esac
done

"$ROOT/scripts/bundle-macos.sh" >"$work/usage.out" 2>"$work/usage.err" || true
if grep -q "usage: bundle-macos.sh <app-binary> <version> <out-dir>" "$work/usage.err"; then
  :
else
  fail "the usage line is missing (got: $(cat "$work/usage.err"))"
fi

expect_exit 2 "a missing binary exits 2" \
  "$ROOT/scripts/bundle-macos.sh" "$work/no-such-binary" v1.2.3 "$work/out-usage"

# -- 2. the bundle: layout, mode, plist, last line ----------------------------

out="$work/dist/app"
# Call it from another working directory, with a relative out-dir, so the
# script's own cwd independence is exercised.
stdout="$(cd "$work" && "$ROOT/scripts/bundle-macos.sh" "$app_bin" v1.2.3 dist/app 2>"$work/stderr.err")"
bundle="$out/Spiral.app"
contents="$bundle/Contents"
plist="$contents/Info.plist"

assert_file --exists "$contents/MacOS/Spiral" "the bundle layout: Contents/MacOS/Spiral"
assert_file --exists "$contents/Resources" "the bundle layout: Contents/Resources"
assert_file --exists "$plist" "the bundle layout: Contents/Info.plist"

if [ ! -x "$contents/MacOS/Spiral" ]; then
  fail "Contents/MacOS/Spiral is not executable"
fi
case "$(perm_of "$contents/MacOS/Spiral")" in
  *rwxr-xr-x*) ;;
  *) fail "Contents/MacOS/Spiral is not mode 0755 ($(perm_of "$contents/MacOS/Spiral"))" ;;
esac

assert_eq "$(plist_value "$plist" CFBundleName)" "Spiral" "Info.plist CFBundleName"
assert_eq "$(plist_value "$plist" CFBundleDisplayName)" "Spiral" "Info.plist CFBundleDisplayName"
assert_eq "$(plist_value "$plist" CFBundleIdentifier)" "io.spiral.app" "Info.plist CFBundleIdentifier"
assert_eq "$(plist_value "$plist" CFBundleExecutable)" "Spiral" "Info.plist CFBundleExecutable"
assert_eq "$(plist_value "$plist" CFBundlePackageType)" "APPL" "Info.plist CFBundlePackageType"
assert_eq "$(plist_value "$plist" CFBundleShortVersionString)" "1.2.3" "Info.plist CFBundleShortVersionString (no leading v)"
assert_eq "$(plist_value "$plist" CFBundleVersion)" "1.2.3" "Info.plist CFBundleVersion"
assert_eq "$(plist_value "$plist" CFBundleIconFile)" "Spiral" "Info.plist CFBundleIconFile"
assert_eq "$(plist_value "$plist" LSMinimumSystemVersion)" "12.0" "Info.plist LSMinimumSystemVersion"
assert_eq "$(plist_value "$plist" NSHighResolutionCapable)" "true" "Info.plist NSHighResolutionCapable"
assert_eq "$(plist_value "$plist" NSDesktopFolderUsageDescription)" "Spiral looks in Desktop for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards." "Info.plist NSDesktopFolderUsageDescription"
assert_eq "$(plist_value "$plist" NSDocumentsFolderUsageDescription)" "Spiral looks in Documents for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards." "Info.plist NSDocumentsFolderUsageDescription"
assert_eq "$(plist_value "$plist" NSDownloadsFolderUsageDescription)" "Spiral looks in Downloads for your project folders while you pick one during first-run setup. Nothing there is read or changed afterwards." "Info.plist NSDownloadsFolderUsageDescription"

if grep -q 'v1\.2\.3' "$plist"; then
  fail "the version in Info.plist still has the leading v"
fi
if have plutil; then
  plutil -lint "$plist" >/dev/null || fail "Info.plist is not a valid plist"
fi

last_line="$(printf '%s\n' "$stdout" | tail -n 1)"
assert_eq "$last_line" "$bundle" "the bundle path is the last line"

# -- 3. the conditional steps: icon (sips/iconutil) and the ad-hoc signature --

if have sips && have iconutil; then
  assert_file --exists "$contents/Resources/Spiral.icns" "the icon is built when sips and iconutil exist"
else
  assert_file --missing "$contents/Resources/Spiral.icns" "the icon is skipped without the tools"
  case "$(cat "$work/stderr.err")" in
    *warning*) ;;
    *) fail "skipping the icon tools did not print a warning" ;;
  esac
fi

if have codesign; then
  codesign --verify "$bundle" || fail "the ad-hoc signature does not verify"
else
  case "$(cat "$work/stderr.err")" in
    *"codesign"*) ;;
    *) fail "skipping codesign did not print a warning" ;;
  esac
fi

# -- 4. a re-bundle replaces the previous bundle ------------------------------

stdout="$(cd "$work" && "$ROOT/scripts/bundle-macos.sh" "$app_bin" v1.2.4 dist/app 2>/dev/null)"
assert_eq "$(plist_value "$plist" CFBundleShortVersionString)" "1.2.4" "a re-bundle overwrites the plist version"

echo "bundle_macos_test.sh: all checks passed"
