#!/usr/bin/env bash
# install.sh - on-machine delivery of a published release (ADR-0001, D16).
#
#   scripts/install.sh [--tag <tag> | --preview] [--repo <owner/repo>] [--home <dir>] [--no-switch]
#
# Pull-based delivery: the machine fetches a release (defaults: the latest
# release of masoudghanbarii/spiral), verifies every asset against the
# release's SHA256SUMS, unpacks it into <home>/versions/<tag>/, health-checks
# the binary, switches <home>/current with an atomic rename and prints one
# JSON line. --home defaults to $SPIRAL_HOME or ~/.spiral, --no-switch
# installs without touching the current symlink, --preview takes the newest
# preview release instead of the latest one. Rolling back is
# scripts/rollback.sh. A release can be pinned with --tag, which also
# answers the GitHub-API rate limit (issue #230).
#
# Exits: 2 usage, 3 checksum mismatch (nothing installed), 4 failed health
# check (the new version directory is removed), 1 everything else (the
# pre-flight checks included: an unsupported platform, no checksum tool, or
# the release lookup and its API errors, issue #230) — and the post-checksum
# archive traps (issue #216): a corrupt, oversized or symlink-escaping
# archive installs nothing and removes the unpacked directory.
set -euo pipefail

# check_checksum_tool (issue #230, trap 1): the archive is worthless when
# its SHA256SUMS cannot be verified, so this runs before the first network
# request — no download starts when verification is impossible.
check_checksum_tool() {
  if command -v sha256sum >/dev/null 2>&1; then
    return 0
  fi
  if command -v shasum >/dev/null 2>&1; then
    return 0
  fi
  echo "install: no checksum tool available: neither sha256sum nor shasum is on PATH" >&2
  echo "install: nothing was downloaded; install one first (sha256sum ships with coreutils, shasum with macOS)" >&2
  exit 1
}

# explain_gh_failure <stderr-file> <what> (issue #230, trap 2): a GitHub
# API failure is never silent and never a bare HTTP status. A rate limit
# suggests pinning the release with --tag; a server error is transient and
# suggests retrying; anything else is the plain failure it was.
explain_gh_failure() {
  local what="$2"
  if grep -Eqi 'rate limit|http 403|http 429' "$1"; then
    echo "install: $what failed: the GitHub API rate limit was reached (HTTP 403/429)" >&2
    echo "install: the limit usually resets within the hour; pin a known release instead of looking the latest one up: $0 --tag v<pin>" >&2
  elif grep -Eqi 'http 5[0-9][0-9]|server error|bad gateway|service unavailable|gateway timeout' "$1"; then
    echo "install: $what failed: GitHub returned a server error (transient, HTTP 5xx)" >&2
    echo "install: retry in a few minutes, or pin a known release with --tag v<pin>" >&2
  else
    echo "install: $what failed; the GitHub API was unreachable or the request was refused" >&2
  fi
}

usage() {
  echo "usage: install.sh [--tag <tag> | --preview] [--repo <owner/repo>] [--home <dir>] [--no-switch]" >&2
  exit 2
}

tag=""
repo="masoudghanbarii/spiral"
home=""
no_switch=0
preview=0

while [ $# -gt 0 ]; do
  case "$1" in
    --tag) [ $# -ge 2 ] || usage; tag="$2"; shift 2 ;;
    --repo) [ $# -ge 2 ] || usage; repo="$2"; shift 2 ;;
    --home) [ $# -ge 2 ] || usage; home="$2"; shift 2 ;;
    --no-switch) no_switch=1; shift ;;
    --preview) preview=1; shift ;;
    *) usage ;;
  esac
done

if [ -n "$tag" ] && [ "$preview" -eq 1 ]; then
  usage
fi
if [ -z "$home" ]; then
  home="${SPIRAL_HOME:-$HOME/.spiral}"
fi

# check_platform (issue #216): the release assets are the macOS-universal
# binaries, so an on-machine delivery anywhere else can never pass the
# health check — refuse before the first request instead of discovering it
# after a full download and unpack.
host_os="$(uname -s 2>/dev/null || true)"
case "$host_os" in
  Darwin) : ;;
  *)
    echo "install: unsupported platform '$host_os': the release assets are the macOS-universal binaries and can never pass the health check here" >&2
    echo "install: nothing was downloaded; on-machine delivery with this installer is macOS only" >&2
    exit 1 ;;
esac

# The pre-flight checksum-tool check (issue #230, trap 1), before any
# network request or download step.
check_checksum_tool

tmp="$(mktemp -d)"
logs="$(mktemp -d)"
trap 'rm -rf "$tmp" "$logs"' EXIT

if [ "$preview" -eq 1 ]; then
  view_log="$logs/gh-release-list.log"
  if ! tag="$(gh release list --repo "$repo" --limit 100 --json tagName,isPrerelease \
    --jq 'map(select(.isPrerelease)) | .[0].tagName // empty' 2>"$view_log")"; then
    explain_gh_failure "$view_log" "reading the preview releases of $repo"
    exit 1
  fi
  if [ -z "$tag" ]; then
    echo "install: $repo has no preview release" >&2
    exit 1
  fi
elif [ -z "$tag" ]; then
  view_log="$logs/gh-release-view.log"
  if ! tag="$(gh release view --repo "$repo" --json tagName --jq .tagName 2>"$view_log")"; then
    explain_gh_failure "$view_log" "reading the latest release of $repo"
    exit 1
  fi
fi

tar_asset="spiral-$tag-macos-universal.tar.gz"
app_asset="Spiral-$tag-macos-universal.zip"

gh release download "$tag" --repo "$repo" --dir "$tmp" \
  --pattern "$tar_asset" --pattern "SHA256SUMS" 2>"$logs/gh-download.log" >/dev/null \
  || { explain_gh_failure "$logs/gh-download.log" "downloading the release assets of $tag"; exit 1; }

# The application archive is optional; a release that has no Spiral.app
# still delivers the CLI.
gh release download "$tag" --repo "$repo" --dir "$tmp" --pattern "$app_asset" >/dev/null \
  || echo "install: no $app_asset on the release (the app archive is optional)" >&2

if [ ! -f "$tmp/$tar_asset" ]; then
  echo "install: the release does not publish $tar_asset" >&2
  exit 1
fi
if [ ! -f "$tmp/SHA256SUMS" ]; then
  echo "install: the release does not publish SHA256SUMS" >&2
  exit 1
fi

# The size cap (issue #216): an asset may be validly checksummed against a
# sums file the attacker also published; an archive of implausible size is
# refused before any unpack. The default cap is 2 GiB and
# SPIRAL_INSTALL_MAX_ARCHIVE_BYTES may lower or raise it deliberately.
max_archive_bytes="${SPIRAL_INSTALL_MAX_ARCHIVE_BYTES:-2147483648}"
case "$max_archive_bytes" in
  '' | *[!0-9]*)
    echo "install: SPIRAL_INSTALL_MAX_ARCHIVE_BYTES must be a number of bytes, got '$max_archive_bytes'" >&2
    exit 1 ;;
esac
for archive in "$tmp/$tar_asset" "$tmp/$app_asset"; do
  [ -f "$archive" ] || continue
  size="$(wc -c <"$archive" | tr -d '[:space:]')"
  if [ "$size" -gt "$max_archive_bytes" ]; then
    echo "install: $(basename "$archive") is $size bytes, over the $max_archive_bytes-byte cap; refusing to unpack a release asset of that size" >&2
    echo "install: raise SPIRAL_INSTALL_MAX_ARCHIVE_BYTES only if the release is known to carry an archive this large" >&2
    exit 1
  fi
done

sha256_of() { # sha256_of <file> — the hex digest, whichever tool exists
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    echo "install: no sha256 tool (shasum or sha256sum) on PATH" >&2
    exit 1
  fi
}

# Step 3: every downloaded asset must match its SHA256SUMS line. Any
# mismatch (or an asset with no line) stops here and installs nothing.
for asset in "$tmp"/*; do
  name="$(basename "$asset")"
  if [ "$name" = "SHA256SUMS" ]; then
    continue
  fi
  expected="$(awk -v file="$name" '$2 == file {print $1}' "$tmp/SHA256SUMS")"
  if [ -z "$expected" ]; then
    echo "install: $name has no checksum in SHA256SUMS" >&2
    exit 3
  fi
  actual="$(sha256_of "$asset")"
  if [ "$actual" != "$expected" ]; then
    echo "install: checksum mismatch for $name (expected $expected, got $actual)" >&2
    exit 3
  fi
done

# Step 4: unpack into <home>/versions/<tag>/ (bin/spiral, and Spiral.app
# when the app archive was published). A re-install of the same tag
# replaces it in place.
version_dir="$home/versions/$tag"
mkdir -p "$home/versions"
rm -rf "$version_dir"
mkdir -p "$version_dir"
tar -xzf "$tmp/$tar_asset" -C "$version_dir" \
  || { echo "install: could not unpack $tar_asset" >&2; rm -rf "$version_dir"; exit 1; }
if [ -f "$tmp/$app_asset" ]; then
  unzip -q -o "$tmp/$app_asset" -d "$version_dir" \
    || { echo "install: could not unpack $app_asset" >&2; rm -rf "$version_dir"; exit 1; }
fi

# Step 4b (issue #216): no entry extracted from either archive may escape
# the version directory through a symlink. A relative target cannot leave
# the directory without a '..' component, and no absolute target may be
# named at all, so both are refused here; a link that stays inside (as any
# legitimate relative link does) is unpacked and installed.
while IFS= read -r -d '' link; do
  target="$(readlink "$link")"
  escaped=""
  case "$target" in
    /*) escaped="an absolute target outside $version_dir" ;;
  esac
  if [ -z "$escaped" ]; then
    IFS='/' read -r -a link_segments <<<"$target"
    for segment in "${link_segments[@]}"; do
      if [ "$segment" = ".." ]; then
        escaped="a '..' traversal outside $version_dir"
        break
      fi
    done
  fi
  if [ -n "$escaped" ]; then
    echo "install: the release archives contain the symlink ${link#"$version_dir/"} -> $target ($escaped); refusing to install an archive that escapes the version directory" >&2
    rm -rf "$version_dir"
    exit 1
  fi
done < <(find "$version_dir" -type l -print0 2>/dev/null)

# Step 5: the health check. bin/spiral --version must print the tag
# without the leading v (the release build stamps it, ADR-0001 D16).
binary="$version_dir/bin/spiral"
expected_version="${tag#v}"
health_fail() {
  echo "install: health check failed for $tag ($1)" >&2
  rm -rf "$version_dir"
  exit 4
}
if [ ! -x "$binary" ]; then
  health_fail "no executable bin/spiral"
fi
version_output="$("$binary" --version 2>/dev/null)" || version_output=""
if [ "$version_output" != "$expected_version" ]; then
  health_fail "bin/spiral --version printed '$version_output' instead of '$expected_version'"
fi

# Step 5b: the desktop app must start, too. --self-check paints one frame
# without a window and prints the version. Bundles from before it existed do not
# carry the Info.plist key; they would open a window, so they are not asked.
app="$version_dir/Spiral.app/Contents"
if [ -d "$version_dir/Spiral.app" ] && grep -q '<key>SpiralSelfCheck</key>' "$app/Info.plist" 2>/dev/null; then
  app_version="$("$app/MacOS/Spiral" --self-check 2>"$logs/app-check.log")" || app_version=""
  if [ "$app_version" != "$expected_version" ]; then
    cat "$logs/app-check.log" >&2
    health_fail "Spiral.app --self-check printed '$app_version' instead of '$expected_version'"
  fi
fi

# Step 6: switch <home>/current to the new version — record the target in
# <home>/previous first, then an atomic rename of a temporary symlink.
current="$home/current"
previous_file="$home/previous"
previous_json="null"
switched="false"
protected="$tag"

# switch_symlink <target> <link> — point <link> at <target> with an atomic
# rename of a temporary symlink. BSD mv follows a destination that is a
# symlink to a directory and has no -T, so rename(2) comes from GNU mv
# first, then python3; where neither exists the fallback is two steps and
# still correct.
switch_symlink() {
  local tmp_link
  tmp_link="$(dirname "$2")/.current.swap.$$.tmp"
  ln -sfn "$1" "$tmp_link"
  if mv -T "$tmp_link" "$2" 2>/dev/null; then
    return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    if python3 -c 'import os, sys; os.replace(sys.argv[1], sys.argv[2])' "$tmp_link" "$2"; then
      return 0
    fi
  fi
  ln -sfn "$1" "$2"
  rm -f "$tmp_link"
}

if [ "$no_switch" -eq 0 ]; then
  if [ -e "$current" ] && [ ! -L "$current" ]; then
    echo "install: $current exists but is not a symlink; not switching" >&2
    exit 1
  fi
  prev_target=""
  if [ -L "$current" ]; then
    prev_target="$(readlink "$current")"
    previous_json="\"$(basename "$prev_target")\""
    printf '%s\n' "$prev_target" > "$previous_file"
  else
    printf 'null\n' > "$previous_file"
  fi
  switch_symlink "versions/$tag" "$current"
  switched="true"
fi

# The targets pruning must never remove: the current one (before and after
# the switch) and the recorded previous one.
if [ -L "$current" ]; then
  protected="$protected $(basename "$(readlink "$current")")"
fi
if [ -f "$previous_file" ]; then
  recorded="$(cat "$previous_file")"
  if [ -n "$recorded" ] && [ "$recorded" != "null" ]; then
    protected="$protected $(basename "$recorded")"
  fi
fi

# Step 7: keep the five newest version directories. Current and previous
# are never removed, even when they fall out of the newest five.
prune_versions() {
  local count=0 name
  while IFS= read -r name; do
    if [ -z "$name" ]; then
      continue
    fi
    count=$((count + 1))
    if [ "$count" -le 5 ]; then
      continue
    fi
    case " $protected " in
      *" $name "*) continue ;;
    esac
    rm -rf "$home/versions/$name"
  done < <(ls -1t "$home/versions" 2>/dev/null)
}
prune_versions

# Step 8: one JSON line. For --no-switch, previous reports the target that
# current already has and switched reports false.
if [ "$switched" = "false" ] && [ -L "$current" ]; then
  previous_json="\"$(basename "$(readlink "$current")")\""
fi
printf '{"installed": "%s", "previous": %s, "switched": %s}\n' "$tag" "$previous_json" "$switched"
