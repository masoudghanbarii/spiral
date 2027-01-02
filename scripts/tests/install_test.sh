#!/usr/bin/env bash
# install_test.sh - the script tests of scripts/install.sh and
# scripts/rollback.sh (issue #20, ADR-0001 D16).
#
# A fake `gh` on PATH serves fixture release assets (built here with tar
# and zip) from a temporary directory, so the tests never touch the
# network. Covered: a successful install (with the optional app archive),
# the checksum mismatch (exit 3, nothing installed), the failed health
# check (exit 4, version directory removed, current untouched), the
# symlink switch, the rollback (and its exit 5 without a previous), the
# --no-switch behaviour, the default-latest lookup through the fake gh,
# the pruning rule (five newest by age, never the current or the
# previous one), the pre-flight checksum-tool check (issue #230, trap 1:
# a PATH without sha256sum or shasum exits 1 before any download) and
# the release-lookup failure modes (issue #230, trap 2: a rate limit, a
# server error and a plain refusal each exit 1 with an actionable
# message) and the archive and platform traps (issue #216: a corrupt
# archive, one over the size cap, one whose symlink escapes the version
# directory all install nothing with a clear reason, a legitimate
# relative symlink still installs, and an unsupported platform refuses
# before the first download).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
PATH_OVERLAY="$(mktemp -d)"
trap 'rm -rf "$work" "$PATH_OVERLAY"' EXIT
PATH="$PATH_OVERLAY:$PATH"
export PATH

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

assert_eq() { # assert_eq <actual> <expected> <what>
  if [ "$1" != "$2" ]; then
    fail "$3: expected [$2], got [$1]"
  fi
}

assert_file() { # assert_file --exists|--missing <path> [what]
  local mode="$1"
  shift
  if [ "$mode" = "--missing" ]; then
    if [ -e "$1" ]; then fail "expected $1 to be absent (${2:-assert_file})"; fi
    return 0
  fi
  if [ ! -e "$1" ]; then fail "expected $1 to exist (${2:-assert_file})"; fi
}

# -- the fake gh ------------------------------------------------------------

FAKE_RELEASES="$work/releases"
mkdir -p "$FAKE_RELEASES"
export FAKE_RELEASES

cat > "$PATH_OVERLAY/gh" <<'FAKEGH'
#!/usr/bin/env bash
# fake gh: serves fixture release assets from $FAKE_RELEASES/<tag>/
set -euo pipefail
printf '%s\n' "$*" >> "${FAKE_GH_LOG:-/dev/null}"
# the failure modes of the latest-release lookup (issue #230, trap 2)
case "${FAKE_VIEW_FAIL:-}" in
  ratelimit)
    echo "HTTP 403: API rate limit exceeded for installation installation-id" >&2
    exit 1 ;;
  server)
    echo "HTTP 502: Bad Gateway" >&2
    exit 1 ;;
  refused)
    echo "gh: not found" >&2
    exit 1 ;;
esac
case "$*" in
  *"release view "*)
    echo "${FAKE_LATEST:-v0.0.0}"
    exit 0 ;;
  *"release list "*)
    echo "${FAKE_PREVIEW:-}"
    exit 0 ;;
esac
case "$*" in
  *"release download "*) ;;
  *)
    echo "fake gh: unexpected command: $*" >&2
    exit 1 ;;
esac
args=("$@")
tag="${2:-}"
dir=""
patterns=()
i=0
while [ "$i" -lt "${#args[@]}" ]; do
  case "${args[$i]}" in
    --repo|-R) i=$((i + 2)) ;;
    --pattern|-p) patterns+=("${args[$((i + 1))]}"); i=$((i + 2)) ;;
    --dir|-D) dir="${args[$((i + 1))]}"; i=$((i + 2)) ;;
    -*) i=$((i + 1)) ;;
    *) tag="${args[$i]}"; i=$((i + 1)) ;;
  esac
done
if [ -z "$tag" ]; then echo "fake gh: release download without a tag" >&2; exit 1; fi
if [ -z "$dir" ]; then echo "fake gh: release download without a directory" >&2; exit 1; fi
matched=0
for pattern in ${patterns[@]+"${patterns[@]}"}; do
  if [ -f "$FAKE_RELEASES/$tag/$pattern" ]; then
    cp "$FAKE_RELEASES/$tag/$pattern" "$dir/"
    matched=1
  fi
done
if [ "$matched" -eq 0 ]; then
  echo "fake gh: no fixture asset matches ${patterns[*]+"${patterns[*]}"}" >&2
  exit 1
fi
FAKEGH
chmod +x "$PATH_OVERLAY/gh"

# -- the fixtures -----------------------------------------------------------

# build_release <tag> <bin version|BAD> [--no-app] - a fixture release:
# the CLI archive (bin/spiral printing its version) at a SHA256SUMS that
# matches it, plus the optional app archive
build_release() {
  local tag="$1" bin_version="$2"
  local fixture="$FAKE_RELEASES/$tag"
  rm -rf "$fixture"
  mkdir -p "$fixture/stage/bin"
  if [ "$bin_version" = "BAD" ]; then
    printf '#!/bin/sh\necho wrong-version\n' > "$fixture/stage/bin/spiral"
  else
    printf '#!/bin/sh\necho %s\n' "$bin_version" > "$fixture/stage/bin/spiral"
  fi
  chmod +x "$fixture/stage/bin/spiral"
  (cd "$fixture/stage" && tar -czf "$fixture/spiral-$tag-macos-universal.tar.gz" bin)
  if [ "${3:-}" != "--no-app" ]; then
    mkdir -p "$fixture/stage/Spiral.app/Contents/MacOS"
    printf '{"CFBundleName": "Spiral"}\n' > "$fixture/stage/Spiral.app/Contents/Info.plist"
    printf 'main\n' > "$fixture/stage/Spiral.app/Contents/MacOS/Spiral"
    (cd "$fixture/stage" && zip -qr "$fixture/Spiral-$tag-macos-universal.zip" Spiral.app)
  fi
  rehash_release "$tag"
}

# rehash_release <tag> - rewrite SHA256SUMS over the assets as published
# (used again by the archive-trap tests, whose assets are republished
# after being tampered with)
rehash_release() {
  local tag="$1"
  local fixture="$FAKE_RELEASES/$tag"
  hash_of() { # hash_of <basename> - the hex digest, whichever tool exists
    if command -v shasum >/dev/null 2>&1; then
      shasum -a 256 "$fixture/$1" | awk '{print $1}'
    else
      sha256sum "$fixture/$1" | awk '{print $1}'
    fi
  }
  : > "$fixture/SHA256SUMS"
  for asset in "$fixture/spiral-$tag-macos-universal.tar.gz" "$fixture"/*.zip; do
    [ -f "$asset" ] || continue
    name="$(basename "$asset")"
    printf '%s  %s\n' "$(cd "$fixture" && hash_of "$name")" "$name" >> "$fixture/SHA256SUMS"
  done
}

# repack_cli <tag> - rebuild the CLI archive from the fixture's stage
# (after the stage was tampered with) and re-hash the release
repack_cli() {
  local tag="$1"
  local fixture="$FAKE_RELEASES/$tag"
  rm -f "$fixture/spiral-$tag-macos-universal.tar.gz"
  (cd "$fixture/stage" && tar -czf "$fixture/spiral-$tag-macos-universal.tar.gz" bin)
  rehash_release "$tag"
}

new_home() { # new_home <label> - an empty install home
  local dir="$work/$1"
  mkdir -p "$dir"
  echo "$dir"
}

# -- 1. a successful install: unpack, switch, default-latest, rollback -------

build_release v0.1.0 0.1.0
home1="$(new_home home1)"
out="$("$ROOT/scripts/install.sh" --tag v0.1.0 --home "$home1")"
assert_eq "$out" '{"installed": "v0.1.0", "previous": null, "switched": true}' "install v0.1.0 prints the JSON line"
assert_file --exists "$home1/versions/v0.1.0/bin/spiral" "successful install unpacks bin/spiral"
assert_file --exists "$home1/versions/v0.1.0/Spiral.app" "the app archive is unpacked"
assert_eq "$(readlink "$home1/current")" "versions/v0.1.0" "current points at the new version"
assert_eq "$(cat "$home1/previous")" "null" "a first install records a null previous"

# the switch: a second install records the previous version
build_release v0.2.0 0.2.0
out="$("$ROOT/scripts/install.sh" --tag v0.2.0 --home "$home1")"
assert_eq "$out" '{"installed": "v0.2.0", "previous": "v0.1.0", "switched": true}' "second install reports the previous"
assert_eq "$(readlink "$home1/current")" "versions/v0.2.0" "current moved to v0.2.0"
assert_eq "$(cat "$home1/previous")" "versions/v0.1.0" "previous holds the version to roll back to"

# the rollback: back, and back again (the left-behind becomes previous)
out="$("$ROOT/scripts/rollback.sh" --home "$home1")"
assert_eq "$out" '{"rolled_back_to": "v0.1.0"}' "rollback prints the version it restored"
assert_eq "$(readlink "$home1/current")" "versions/v0.1.0" "current points at the restored version"
assert_eq "$(cat "$home1/previous")" "versions/v0.2.0" "the left-behind version became previous"
out="$("$ROOT/scripts/rollback.sh" --home "$home1")"
assert_eq "$out" '{"rolled_back_to": "v0.2.0"}' "a second rollback comes back"
assert_eq "$(readlink "$home1/current")" "versions/v0.2.0" "current is on v0.2.0 again"

# the default tag comes from the fake gh's release view
build_release v0.2.1 0.2.1
FAKE_LATEST=v0.2.1 "$ROOT/scripts/install.sh" --home "$home1" > "$work/latest.json"
grep -q '"installed": "v0.2.1"' "$work/latest.json" || fail "default-latest install did not install v0.2.1"
assert_eq "$(readlink "$home1/current")" "versions/v0.2.1" "current is on the default-latest install"

# expect_exit <code> <what> <cmd...> - run a command, assert its exit code
expect_exit() {
  local want="$1" what="$2"
  shift 2
  local rc=0
  "$@" >/dev/null 2>&1 || rc=$?
  assert_eq "$rc" "$want" "$what (exit was $rc)"
}

# -- 2. a checksum mismatch exits 3 and installs nothing ----------------------

build_release v0.3.0 0.3.0
home2="$(new_home home2)"
printf '%s  spiral-v0.3.0-macos-universal.tar.gz\n' \
  0000000000000000000000000000000000000000000000000000000000000000 \
  > "$FAKE_RELEASES/v0.3.0/SHA256SUMS"
expect_exit 3 "a checksum mismatch exits 3" \
  "$ROOT/scripts/install.sh" --tag v0.3.0 --home "$home2"
assert_file --missing "$home2/versions/v0.3.0" "checksum mismatch: the version is not installed"
assert_file --missing "$home2/current" "checksum mismatch: current is untouched"

# an asset absent from SHA256SUMS is a mismatch, too
printf '0000000000000000000000000000000000000000000000000000000000000000  nothing\n' \
  > "$FAKE_RELEASES/v0.3.0/SHA256SUMS"
expect_exit 3 "an unlisted asset exits 3" \
  "$ROOT/scripts/install.sh" --tag v0.3.0 --home "$home2"
assert_file --missing "$home2/versions/v0.3.0" "unlisted asset: still nothing installed"

# -- 3. a failed health check exits 4, removes the version, keeps current -----

build_release v0.4.0 0.4.0
home3="$(new_home home3)"
"$ROOT/scripts/install.sh" --tag v0.4.0 --home "$home3" >/dev/null
build_release v0.5.0 BAD
expect_exit 4 "a failed health check exits 4" \
  "$ROOT/scripts/install.sh" --tag v0.5.0 --home "$home3"
assert_file --missing "$home3/versions/v0.5.0" "health check: the failed version directory is removed"
assert_eq "$(readlink "$home3/current")" "versions/v0.4.0" "current still points at the healthy version"
build_release v0.5.0 0.5.0
"$ROOT/scripts/install.sh" --tag v0.5.0 --home "$home3" >/dev/null
assert_eq "$(readlink "$home3/current")" "versions/v0.5.0" "a later install switches again"

# -- 4. --no-switch installs and leaves current and previous alone -------------

home4="$(new_home home4)"
build_release v0.6.0 0.6.0
out="$("$ROOT/scripts/install.sh" --tag v0.6.0 --home "$home4" --no-switch)"
assert_eq "$out" '{"installed": "v0.6.0", "previous": null, "switched": false}' "--no-switch reports switched=false"
assert_file --missing "$home4/current" "--no-switch: current is not created"
assert_file --exists "$home4/versions/v0.6.0/bin/spiral" "--no-switch: the version is still unpacked"
"$ROOT/scripts/install.sh" --tag v0.6.0 --home "$home4" >/dev/null # the same tag, switched
assert_eq "$(readlink "$home4/current")" "versions/v0.6.0" "a later switched install moves current"

# -- 5. a rollback without a previous version exits 5 ---------------------------

home5="$(new_home home5)"
expect_exit 5 "a rollback with no recorded previous exits 5" \
  "$ROOT/scripts/rollback.sh" --home "$home5"
printf 'null\n' > "$home5/previous"
expect_exit 5 "a null previous also exits 5" \
  "$ROOT/scripts/rollback.sh" --home "$home5"

# -- 6. pruning keeps the five newest, never the current or previous one --------

home6="$(new_home home6)"
prune_tag=""
for n in 1 2 3 4 5 6 7; do
  prune_tag="v1.$n.0"
  build_release "$prune_tag" "${prune_tag#v}" --no-app
  "$ROOT/scripts/install.sh" --tag "$prune_tag" --home "$home6" >/dev/null
  touch -t "20260${n}010000" "$home6/versions/$prune_tag"
done
assert_file --missing "$home6/versions/v1.1.0" "pruning: the oldest version is pruned"
assert_file --missing "$home6/versions/v1.2.0" "pruning: the second-oldest version is pruned"
assert_file --exists "$home6/versions/v1.3.0" "pruning: the fifth-newest version is kept"
assert_eq "$(readlink "$home6/current")" "versions/v1.7.0" "pruning keeps current"
assert_eq "$(cat "$home6/previous")" "versions/v1.6.0" "pruning keeps previous"

# current and previous are never pruned, even when their mtimes are the
# oldest ones: roll back, age the two versions in use, and pile on installs
# without switching - the five newest stay, and the two in use stay with them
"$ROOT/scripts/rollback.sh" --home "$home6" >/dev/null # current <- v1.6.0, previous <- v1.7.0
touch -t 202601010000 "$home6/versions/v1.6.0" # the current version, the oldest
touch -t 202601020000 "$home6/versions/v1.7.0" # the previous version, next
for n in 0 1 2 3 4; do
  build_release "v2.$n.0" "2.$n.0" --no-app
  "$ROOT/scripts/install.sh" --tag "v2.$n.0" --home "$home6" --no-switch >/dev/null
done
assert_file --exists "$home6/versions/v1.6.0" "pruning: the current version is never pruned"
assert_file --exists "$home6/versions/v1.7.0" "pruning: the previous version is never pruned"
assert_file --missing "$home6/versions/v1.5.0" "pruning: an unprotected version past the newest five is pruned"
assert_file --exists "$home6/versions/v2.2.0" "pruning: the five newest versions are kept"
assert_eq "$(readlink "$home6/current")" "versions/v1.6.0" "current is as the rollback left it"
assert_eq "$(cat "$home6/previous")" "versions/v1.7.0" "previous is as the rollback left it"

# -- 7. the pre-flight check (issue #230, trap 1): no checksum tool, no download

FAKE_GH_LOG="$work/gh.log"
export FAKE_GH_LOG

# no_checksum_path - a PATH overlay identical to a bare minimum except
# that neither sha256sum nor shasum is on it
no_checksum_path() {
  local d="$work/nochecksum" p t
  mkdir -p "$d"
  for t in bash sh tar unzip awk basename dirname mkdir rm mv ln ls cat \
    readlink mktemp sed grep printf sleep uname; do
    if p="$(command -v "$t" 2>/dev/null)"; then
      ln -sf "$p" "$d/$t"
    fi
  done
  echo "$d"
}

build_release v3.0.0 3.0.0
home7="$(new_home home7)"
set +e
err="$(PATH="$(no_checksum_path)" bash "$ROOT/scripts/install.sh" --tag v3.0.0 --home "$home7" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "a missing checksum tool exits 1 before any download (exit was $rc)"
printf '%s' "$err" | grep -q sha256sum || fail "the missing-tool message does not name sha256sum"
printf '%s' "$err" | grep -q shasum || fail "the missing-tool message does not name shasum"
if [ -s "$FAKE_GH_LOG" ]; then
  fail "the installer downloaded (gh was called: $(cat "$FAKE_GH_LOG")) before verifying the checksum tool exists"
fi
assert_file --missing "$home7/versions/v3.0.0" "missing checksum tool: nothing was installed"

# -- 8. the release-lookup failure modes (issue #230, trap 2) -----------------

home8="$(new_home home8)"
FAKE_VIEW_FAIL=ratelimit
export FAKE_VIEW_FAIL
set +e
err="$("$ROOT/scripts/install.sh" --home "$home8" 2>&1 >/dev/null)"
rc=$?
set -e
unset FAKE_VIEW_FAIL
assert_eq "$rc" "1" "a rate-limited release lookup exits 1 (exit was $rc)"
printf '%s' "$err" | grep -qi "rate limit" || fail "the rate-limit message does not explain the rate limit"
printf '%s' "$err" | grep -q -- "--tag" || fail "the rate-limit message does not suggest pinning a release with --tag"
if [ "$(wc -l < "$FAKE_GH_LOG" | tr -d ' ')" != "1" ]; then
  fail "a rate-limited lookup downloaded (gh calls: $(cat "$FAKE_GH_LOG"))"
fi
assert_file --missing "$home8/versions" "a rate-limited lookup installs nothing"

set +e
FAKE_VIEW_FAIL=server
export FAKE_VIEW_FAIL
err="$("$ROOT/scripts/install.sh" --home "$home8" 2>&1 >/dev/null)"
rc=$?
set -e
unset FAKE_VIEW_FAIL
assert_eq "$rc" "1" "a GitHub server error exits 1 (exit was $rc)"
printf '%s' "$err" | grep -qi "transient" || fail "the server-error message does not say the error is transient"
printf '%s' "$err" | grep -qi "retry" || fail "the server-error message does not suggest retrying"

FAKE_VIEW_FAIL=refused
export FAKE_VIEW_FAIL
set +e
err="$("$ROOT/scripts/install.sh" --home "$home8" 2>&1 >/dev/null)"
rc=$?
set -e
unset FAKE_VIEW_FAIL
assert_eq "$rc" "1" "an unrelated lookup failure exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "unreachable or the request was refused" \
  || fail "the fallback failure message is missing (output: $err)"

# -- 9. the archive and platform traps (issue #216) ----------------------------
#
# A tampered release asset that still carries a valid SHA256SUMS line -
# the attacker publishes both - cannot install: an unpackable garbage
# archive exits 1 cleaning up after itself, an asset over the size cap is
# refused before the unpack, and a symlink that escapes the version
# directory is refused with the link and target named, while a legitimate
# relative symlink inside the directory still installs. An unsupported
# platform refuses before the first download.

# 9a. a corrupt archive (valid checksum, tar fails) exits 1, removes the
# failed version directory and leaves current untouched
build_release v4.0.0 4.0.0
home9="$(new_home home9)"
"$ROOT/scripts/install.sh" --tag v4.0.0 --home "$home9" >/dev/null
build_release v4.1.0 4.1.0
printf 'this file is not a tar archive\n' \
  > "$FAKE_RELEASES/v4.1.0/spiral-v4.1.0-macos-universal.tar.gz"
# the corrupted asset is republished WITH a matching checksum line, the
# shape of a tampered release: the checksum pass cannot be the guard here
rehash_release v4.1.0
home9_v4_1_0="$home9/versions/v4.1.0"
set +e
err="$("$ROOT/scripts/install.sh" --tag v4.1.0 --home "$home9" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "a corrupt archive exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "could not unpack" || fail "the corrupt-archive message does not name the unpack failure (err: $err)"
assert_file --missing "$home9_v4_1_0" "corrupt archive: the failed install left no version directory"
assert_eq "$(readlink "$home9/current")" "versions/v4.0.0" "corrupt archive: current is untouched"

# 9b. a symlink escaping the version directory is refused, link and target named
build_release v4.2.0 4.2.0
ln -s ../../../outside-the-home "$FAKE_RELEASES/v4.2.0/stage/bin/outside-link"
repack_cli v4.2.0
home10="$(new_home home10)"
set +e
err="$("$ROOT/scripts/install.sh" --tag v4.2.0 --home "$home10" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "a symlink escaping the version directory exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "escapes the version directory" \
  || fail "the symlink-escape message is missing (err: $err)"
printf '%s' "$err" | grep -q "outside-link" || fail "the symlink-escape message does not name the escaping link"
assert_file --missing "$home10/versions/v4.2.0" "symlink escape: the unpacked directory was removed"
assert_file --missing "$home10/current" "symlink escape: current was never switched"

# 9c. a legitimate relative symlink inside the version directory still installs
build_release v4.3.0 4.3.0
ln -s spiral "$FAKE_RELEASES/v4.3.0/stage/bin/spiral-linked"
repack_cli v4.3.0
home11="$(new_home home11)"
"$ROOT/scripts/install.sh" --tag v4.3.0 --home "$home11" >/dev/null
assert_file --exists "$home11/versions/v4.3.0/bin/spiral" "an internal symlink survives the escape scan"
assert_file --exists "$home11/versions/v4.3.0/bin/spiral-linked" "the internal relative link is installed"
assert_eq "$(readlink "$home11/versions/v4.3.0/bin/spiral-linked")" "spiral" "the internal link kept its target"

# 9d. an asset over the size cap is refused before the unpack;
# SPIRAL_INSTALL_MAX_ARCHIVE_BYTES sets it
build_release v4.4.0 4.4.0
home12="$(new_home home12)"
set +e
err="$(SPIRAL_INSTALL_MAX_ARCHIVE_BYTES=16 "$ROOT/scripts/install.sh" --tag v4.4.0 --home "$home12" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "an asset over the size cap exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "byte cap" || fail "the size-cap message does not name the cap (err: $err)"
printf '%s' "$err" | grep -q "SPIRAL_INSTALL_MAX_ARCHIVE_BYTES" \
  || fail "the size-cap message does not name the override (err: $err)"
assert_file --missing "$home12/versions/v4.4.0" "size cap: nothing was unpacked"
assert_file --missing "$home12/current" "size cap: current was never switched"
# without the override the same install succeeds (the default cap applies)
"$ROOT/scripts/install.sh" --tag v4.4.0 --home "$home12" >/dev/null
assert_file --exists "$home12/versions/v4.4.0/bin/spiral" "without the override the install passes the default cap"
# a non-numeric override is refused
set +e
err="$(SPIRAL_INSTALL_MAX_ARCHIVE_BYTES=big "$ROOT/scripts/install.sh" --tag v4.4.0 --home "$home12" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "a non-numeric size cap exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "must be a number of bytes" \
  || fail "the non-numeric cap message is missing (err: $err)"

# 9e. an unsupported platform refuses before the first download
build_release v4.5.0 4.5.0
home13="$(new_home home13)"
fake_uname="$work/fake-uname"
mkdir -p "$fake_uname"
cat > "$fake_uname/uname" <<'FAKEUNAME'
#!/usr/bin/env bash
printf '%s\n' "${FAKE_UNAME_S:-Linux}"
FAKEUNAME
chmod +x "$fake_uname/uname"
gh_lines_before="$(wc -l < "$FAKE_GH_LOG" | tr -d ' ')"
set +e
err="$(PATH="$fake_uname:$PATH" FAKE_UNAME_S=Linux "$ROOT/scripts/install.sh" --tag v4.5.0 --home "$home13" 2>&1 >/dev/null)"
rc=$?
set -e
assert_eq "$rc" "1" "an unsupported platform exits 1 (exit was $rc)"
printf '%s' "$err" | grep -q "unsupported platform" \
  || fail "the platform message does not name the unsupported platform (err: $err)"
printf '%s' "$err" | grep -q "Linux" || fail "the platform message does not name the platform that was refused"
if [ "$(wc -l < "$FAKE_GH_LOG" | tr -d ' ')" != "$gh_lines_before" ]; then
  fail "an unsupported platform check downloaded (gh calls: $(cat "$FAKE_GH_LOG"))"
fi
assert_file --missing "$home13/versions" "unsupported platform: nothing was installed"

# -- the desktop app must start before the switch -----------------------------

# app_release <tag> <self-check body> - a release whose app answers --self-check
app_release() {
  build_release "$1" "${1#v}"
  local fixture="$FAKE_RELEASES/$1"
  printf '<plist><dict><key>SpiralSelfCheck</key><true/></dict></plist>\n' \
    > "$fixture/stage/Spiral.app/Contents/Info.plist"
  printf '#!/bin/sh\n[ "$1" = --self-check ] || exit 9\n%s\n' "$2" \
    > "$fixture/stage/Spiral.app/Contents/MacOS/Spiral"
  chmod +x "$fixture/stage/Spiral.app/Contents/MacOS/Spiral"
  rm -f "$fixture/Spiral-$1-macos-universal.zip"
  (cd "$fixture/stage" && zip -qr "$fixture/Spiral-$1-macos-universal.zip" Spiral.app)
  rehash_release "$1"
}
home_app="$(new_home home-app)"
app_release v6.0.0 'echo 6.0.0'
"$ROOT/scripts/install.sh" --tag v6.0.0 --home "$home_app" >/dev/null
app_release v6.1.0 'echo "no first frame" >&2; exit 1'
expect_exit 4 "an app that cannot start exits 4" "$ROOT/scripts/install.sh" --tag v6.1.0 --home "$home_app"
app_release v6.2.0 'echo 6.1.9'
expect_exit 4 "an app of another version exits 4" "$ROOT/scripts/install.sh" --tag v6.2.0 --home "$home_app"
assert_file --missing "$home_app/versions/v6.1.0" "a broken app is not installed"
assert_eq "$(readlink "$home_app/current")" "versions/v6.0.0" "current stays on the app that starts"

# -- previews are installed only when asked for -------------------------------

build_release v6.3.0-preview.1 6.3.0-preview.1
expect_exit 1 "no preview release exits 1" "$ROOT/scripts/install.sh" --preview --home "$home_app"
expect_exit 2 "--tag and --preview exclude each other" \
  "$ROOT/scripts/install.sh" --preview --tag v6.0.0 --home "$home_app"
FAKE_PREVIEW=v6.3.0-preview.1 "$ROOT/scripts/install.sh" --preview --home "$home_app" >/dev/null
assert_eq "$(readlink "$home_app/current")" "versions/v6.3.0-preview.1" "--preview installs the newest preview"

echo "install_test.sh: all checks passed"
