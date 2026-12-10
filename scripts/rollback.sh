#!/usr/bin/env bash
# rollback.sh - switch <home>/current back to the version recorded in
# <home>/previous by scripts/install.sh (ADR-0001, D16). Rolling back is
# switching the symlink back.
#
#   scripts/rollback.sh [--home <dir>]
#
# --home defaults to $SPIRAL_HOME or ~/.spiral. The target being left
# behind becomes the new <home>/previous, so a second rollback comes back.
# Prints {"rolled_back_to": "<tag>"}; exits 5 when there is no previous
# version.
set -euo pipefail

usage() {
  echo "usage: rollback.sh [--home <dir>]" >&2
  exit 2
}

home=""
while [ $# -gt 0 ]; do
  case "$1" in
    --home) [ $# -ge 2 ] || usage; home="$2"; shift 2 ;;
    *) usage ;;
  esac
done

if [ -z "$home" ]; then
  home="${SPIRAL_HOME:-$HOME/.spiral}"
fi

current="$home/current"
previous_file="$home/previous"

recorded="$(cat "$previous_file" 2>/dev/null)" || recorded=""
if [ -z "$recorded" ] || [ "$recorded" = "null" ]; then
  echo "rollback: no previous version recorded in $previous_file" >&2
  exit 5
fi

if [ ! -e "$home/versions/$(basename "$recorded")" ]; then
  echo "rollback: the previous version $(basename "$recorded") is not installed under $home/versions" >&2
  exit 1
fi

if [ -e "$current" ] && [ ! -L "$current" ]; then
  echo "rollback: $current exists but is not a symlink" >&2
  exit 1
fi

# The version being left behind becomes the previous one, so a rollback can
# be undone by undoing it.
if [ -L "$current" ]; then
  printf '%s\n' "$(readlink "$current")" > "$previous_file"
fi

# switch_symlink <target> <link> — point <link> at <target> with an atomic
# rename of a temporary symlink (same swap as scripts/install.sh: BSD mv
# follows a destination that is a symlink to a directory, so rename(2)
# comes from GNU mv first, then from python3, then a two-step fallback).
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

switch_symlink "$recorded" "$current"

printf '{"rolled_back_to": "%s"}\n' "$(basename "$recorded")"
