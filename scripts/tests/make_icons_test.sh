#!/usr/bin/env bash
# make_icons_test.sh - the script test of scripts/make-icons.sh
# (issue #46, design system D5).
#
# Runs the generator into temporary output directories (never the repo tree)
# and checks: the argument handling (exit 2 on an option or a second
# argument), the three mark PNGs with their self-check lines, the source
# bbox report, the conditional steps (an SVG only with potrace; the iconset
# and the icon only with sips and iconutil, the icns reopening with every
# size), reproducibility (two runs, byte-identical every file), and the
# acceptance check re-stated against the files themselves: corners
# transparent, centre populated, marks in their token colour.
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

have() { command -v "$1" >/dev/null 2>&1; }

hashes() { # hashes <dir> - one "hash  relative-path" line per generated file
  (cd "$1" && find . -type f -print0 | sort -z | xargs -0 shasum -a 256)
}

# -- 1. argument handling ------------------------------------------------------

expect_exit 2 "an option exits 2" "$ROOT/scripts/make-icons.sh" --wat
expect_exit 2 "a second argument exits 2" \
  "$ROOT/scripts/make-icons.sh" "$work/a" "$work/b"

# -- 2. a run: the mark PNGs and the reported source bbox ----------------------

a="$work/run-a"
stdout="$("$ROOT/scripts/make-icons.sh" "$a")"

for f in spiral-mark.png spiral-mark-gold.png spiral-mark-dark.png; do
  assert_file --exists "$a/$f" "the marks: $f"
done
grep -q "^ok   spiral-mark.png" <<<"$stdout" || fail "spiral-mark.png has no self-check line"
grep -q "touches the left edge" <<<"$stdout" || fail "the source bbox does not report the left edge"

# -- 3. a second run: every file must be byte-identical -------------------------

b="$work/run-b"
stdout2="$("$ROOT/scripts/make-icons.sh" "$b")"
if ! diff <(hashes "$a") <(hashes "$b"); then
  fail "two runs produced different bytes"
fi
assert_eq "$stdout2" "$stdout" "two runs, the same report"

# -- 4. the conditional steps, exactly as run-1 printed them --------------------

if grep -q "^warn potrace" <<<"$stdout"; then
  if have potrace; then fail "warned about potrace although it is on PATH"; fi
  assert_file --missing "$a/spiral-mark.svg" "no potrace, no spiral-mark.svg"
else
  assert_file --exists "$a/spiral-mark.svg" "spiral-mark.svg with potrace on PATH"
fi

if have sips && have iconutil; then
  assert_file --exists "$a/AppIcon.icns" "AppIcon.icns"
  for want_pixels in 16 32 64 128 256 512 1024; do
    found=""
    for f in "$a/AppIcon.iconset"/*.png; do
      px="$(sips -g pixelWidth "$f" 2>/dev/null | awk '/pixelWidth/{print $2}')"
      if [ "$px" = "$want_pixels" ]; then
        found="$f"
        break
      fi
    done
    [ -n "$found" ] || fail "the iconset has no ${want_pixels}px member"
  done
  largest="$(sips -g pixelWidth "$a/AppIcon.icns" 2>/dev/null | awk '/pixelWidth/{print $2}')"
  assert_eq "$largest" "1024" "AppIcon.icns largest member"
else
  assert_file --missing "$a/AppIcon.icns" "no sips/iconutil, no AppIcon.icns"
  assert_file --missing "$a/AppIcon.iconset" "no sips/iconutil, no AppIcon.iconset"
  grep -q "^warn sips/iconutil" <<<"$stdout" || fail "the skipped icon steps are not reported"
fi

# -- 5. the marks' acceptance check, re-stated against the files: a small
# correct PNG decoder (all five row filters), independent of the one in
# make-icons.sh; corners transparent, centre populated, mark in token colour.

python3 - "$a" <<'PY'
import struct, sys, zlib

dir_ = sys.argv[1]


def png_decode(path):
    data = open(path, "rb").read()
    assert data[:8] == bytes((137, 80, 78, 71, 13, 10, 26, 10)), path
    w = h = None
    idat = []
    pos = 8
    while pos + 8 <= len(data):
        (ln,) = struct.unpack_from(">I", data, pos)
        typ = data[pos + 4:pos + 8]
        body = data[pos + 8:pos + 8 + ln]
        pos += 12 + ln
        if typ == b"IHDR":
            w, h, depth, ct, comp, filt, il = struct.unpack(">IIBBBBB", body)
            assert (depth, ct, comp, filt, il) == (8, 6, 0, 0, 0), path
        elif typ == b"IDAT":
            idat.append(body)
        elif typ == b"IEND":
            break
    raw = zlib.decompress(b"".join(idat))
    stride = w * 4
    assert len(raw) == (stride + 1) * h, path
    lines, prev, p = [], bytes(stride), 0
    for y in range(h):
        f = raw[p]
        p += 1
        line = bytearray(raw[p:p + stride])
        p += stride
        for i in range(stride):
            a = line[i - 4] if i >= 4 else 0
            b = prev[i]
            c = prev[i - 4] if i >= 4 else 0
            if f == 1:                                    # Sub
                line[i] = (line[i] + a) & 255
            elif f == 2:                                  # Up
                line[i] = (line[i] + b) & 255
            elif f == 3:                                  # Average
                line[i] = (line[i] + ((a + b) >> 1)) & 255
            elif f == 4:                                  # Paeth
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                pred = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pred) & 255
        assert f <= 4, (path, "row filter")
        lines.append(bytes(line))
        prev = line
    return w, h, b"".join(lines)


names = ("spiral-mark.png", "spiral-mark-gold.png", "spiral-mark-dark.png")
colours = {(255, 255, 255), (255, 194, 26), (9, 9, 11)}
for name in names:
    w, h, px = png_decode(f"{dir_}/{name}")
    assert (w, h) == (728, 728), (name, w, h)
    for corner in range(4):
        x = (w - 1) * (corner % 2)
        y = (h - 1) * (corner // 2)
        assert px[(y * w + x) * 4 + 3] == 0, (name, "corner opaque")
    lo, hi = round(w * 0.4), round(w * 0.6)
    seen, colour = 0, None
    for y in range(lo, hi + 1):
        for x in range(lo, hi + 1):
            o = (y * w + x) * 4
            if px[o + 3]:
                seen += 1
                colour = (px[o], px[o + 1], px[o + 2])
    assert seen, (name, "empty centre")
    assert colour in colours, (name, colour)
print("mark checks passed")
PY

echo "--- ok: make_icons_test.sh"
