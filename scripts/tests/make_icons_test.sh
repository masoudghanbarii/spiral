#!/usr/bin/env bash
# make_icons_test.sh - the script test of scripts/make-icons.sh
# (issue #46, design system D5, corrected: the grey-blue square is part of
# the logo).
#
# Runs the generator into temporary output directories (never the repo tree)
# and checks: the argument handling (exit 2 on an option or a second
# argument), the three mark PNGs plus the full-logo PNG with their self-check
# lines, the source bbox report (the spiral is clipped at the source's left
# edge), both geometry SVGs, the conditional steps (the iconset and the icns
# only with sips and iconutil, the icns reopening with every size, small
# members spiral-only), reproducibility (two runs, byte-identical every
# file), and the acceptance check re-stated against the files themselves:
# corners transparent, centre populated, marks in their token colour, the
# square in the full logo and absent from the marks.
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

# -- 2. a run: the mark PNGs, the full logo, the SVGs and the report -----------

a="$work/run-a"
stdout="$("$ROOT/scripts/make-icons.sh" "$a")"

for f in spiral-mark.png spiral-mark-gold.png spiral-mark-dark.png \
  spiral-logo-full.png spiral-mark.svg spiral-logo-full.svg; do
  assert_file --exists "$a/$f" "the assets: $f"
done
for f in spiral-mark.png spiral-mark-gold.png spiral-mark-dark.png \
  spiral-logo-full.png spiral-mark.svg spiral-logo-full.svg; do
  grep -q "^ok   $f" <<<"$stdout" || fail "$f has no self-check line"
done
grep -q "touches the left edge" <<<"$stdout" || fail "the source bbox does not report the left edge"

# -- 3. a second run: every file must be byte-identical -------------------------

b="$work/run-b"
stdout2="$("$ROOT/scripts/make-icons.sh" "$b")"
if ! diff <(hashes "$a") <(hashes "$b"); then
  fail "two runs produced different bytes"
fi
assert_eq "$stdout2" "$stdout" "two runs, the same report"

# -- 4. the conditional steps, exactly as run-1 printed them --------------------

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

# -- 5. the acceptance check, re-stated against the files: a small correct
# PNG decoder (all five row filters), independent of the one in
# make-icons.sh; corners transparent, centre populated, marks in their token
# colour; the square in the full logo and absent from the marks; the icons
# keep the square above 32 px and drop it at 32 px and below; the SVGs parse,
# carry one polyline (round caps) plus the ring in the full logo, and their
# re-rasterised spiral matches their PNG.

python3 - "$a" <<'PY'
import struct, sys, zlib
import xml.etree.ElementTree as ET

dir_ = sys.argv[1]
SQUARE = (107, 118, 144)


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


def near(c, ref, tol=2):
    return all(abs(c[i] - ref[i]) <= tol for i in range(3))


# the marks: token colour, corners transparent, centre populated, 12 px pad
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

# the full logo: the square present, the centre white, corners transparent
w, h, px = png_decode(f"{dir_}/spiral-logo-full.png")
assert w == h, (w, h)
square = sum(1 for i in range(w * h)
             if px[i * 4 + 3] >= 200 and (px[i * 4], px[i * 4 + 1], px[i * 4 + 2]) == SQUARE)
assert square > 1000, ("spiral-logo-full.png", "the square is missing", square)
for corner in range(4):
    x = (w - 1) * (corner % 2)
    y = (h - 1) * (corner // 2)
    assert px[(y * w + x) * 4 + 3] == 0, ("spiral-logo-full.png", "corner opaque")
x0 = y0 = w
x1 = y1 = 0
for i in range(w * h):
    if px[i * 4 + 3]:
        y, x = divmod(i, w)
        x0, x1 = min(x0, x), max(x1, x)
        y0, y1 = min(y0, y), max(y1, y)
assert x0 >= 12 and y0 >= 12 and w - 1 - x1 >= 12 and h - 1 - y1 >= 12, \
    ("spiral-logo-full.png", "under 12 px padding", (x0, y0, x1, y1))
lo, hi = round(w * 0.4), round(w * 0.6)
seen = 0
for y in range(lo, hi + 1):
    for x in range(lo, hi + 1):
        o = (y * w + x) * 4
        if px[o + 3]:
            assert near((px[o], px[o + 1], px[o + 2]), (255, 255, 255)), \
                ("spiral-logo-full.png", (px[o], px[o + 1], px[o + 2]), "centre not white")
            seen += 1
assert seen, ("spiral-logo-full.png", "empty centre")
# the spiral crosses the square edge: white pixels on the ring path
ring_white = 0
for i in range(w * h):
    o = i * 4
    y, x = divmod(i, w)
    if px[o + 3] >= 128 and (px[o], px[o + 1], px[o + 2]) == SQUARE:
        for dy, dx in ((0, 4), (0, -4), (4, 0), (-4, 0)):
            yy, xx = y + dy, x + dx
            p0 = (yy * w + xx) * 4
            if 0 <= yy < h and 0 <= xx < w and px[p0 + 3] >= 128 \
                    and (px[p0], px[p0 + 1], px[p0 + 2]) == (255, 255, 255):
                ring_white += 1
                break
assert ring_white > 50, ("spiral-logo-full.png", "spiral does not cross the square", ring_white)
print(f"full-logo checks passed ({square} square px, {ring_white} crossings)")

import os

iconset = f"{dir_}/AppIcon.iconset"
# the iconset exists only on tool-backed platforms (sips + iconutil);
# on a tool-less runner the member assertions are vacuous (issue #191
# fork-PR hosted-runner case - the generation section asserts the
# iconset's absence above).
if os.path.isdir(iconset):
    # the iconset members: the square above 32 px, spiral-only at 32 px and below
    members = {
        "icon_16x16.png": 16, "icon_16x16@2x.png": 32, "icon_32x32.png": 32,
        "icon_32x32@2x.png": 64, "icon_128x128.png": 128, "icon_128x128@2x.png": 256,
        "icon_256x256.png": 256, "icon_256x256@2x.png": 512,
        "icon_512x512.png": 512, "icon_512x512@2x.png": 1024,
    }
    for name, size in sorted(members.items(), key=lambda kv: kv[1]):
        w, h, px = png_decode(f"{dir_}/AppIcon.iconset/{name}")
        assert (w, h) == (size, size), (name, w, h)
        counts = {"sq": 0, "spiral": 0}
        for i in range(w * h):
            o = i * 4
            if px[o + 3] >= 200:
                c = (px[o], px[o + 1], px[o + 2])
                # the square's blue-grey hue (b-r = 37) survives any scaling;
                # the plate and the border stay within b-r <= 6
                if c[2] - c[0] >= 10:
                    counts["sq"] += 1
                # the spiral at small sizes is a grey blend of white over the
                # plate, still far brighter than the plate (max ~9) and the
                # border (~26 at 16 px, dimmer when scaled)
                elif min(c) >= 45 and max(c) - min(c) <= 12:
                    counts["spiral"] += 1
        assert counts["spiral"] > 0, (name, "no spiral", counts)
        if size <= 32:
            assert counts["sq"] == 0, (name, "the square leaks at a small size", counts["sq"])
        else:
            assert counts["sq"] > 0, (name, "the square is missing", counts["sq"])
    print("iconset member checks passed")
else:
    print("iconset member checks skipped - no sips/iconutil")

# the SVGs: parse, one polyline with round caps, ring only in the full logo,
# re-rasterised spiral vs the PNG it belongs to
NS = "{http://www.w3.org/2000/svg}"
def svg_iou(name, sw_lo):
    root = ET.parse(f"{dir_}/{name}").getroot()
    side = root.get("width")
    rects = root.findall(f".//{NS}rect")
    ring = [r for r in rects if r.get("stroke") == "#6B7690"]
    assert len(ring) == (1 if name.endswith("full.svg") else 0), (name, "ring rect count")
    if ring:
        r = ring[0]
        assert (round(float(r.get("width"))), round(float(r.get("height"))),
                float(r.get("stroke-width"))) == (522, 522, 6), (name, "ring rect",)
    path = root.find(f".//{NS}path")
    assert path.get("stroke") == "#FFFFFF" and float(path.get("stroke-width")) == 15 \
        and path.get("stroke-linecap") == "round", (name, "the polyline attributes")
    import math, re
    nums = [float(v) for v in re.findall(r"-?\d+\.?\d*", path.get("d"))]
    pts = [(nums[i], nums[i + 1]) for i in range(0, len(nums), 2)]
    assert len(pts) > 1000, (name, "too few points", len(pts))
    side_i = int(float(side))
    w, h, px = png_decode(f"{dir_}/{name.replace('.svg', '.png')}")
    assert (side_i, side_i) == (w, h), (name, "the svg and png sizes", side_i, w, h)
    clip = root.find(f".//{NS}clipPath/{NS}rect")
    clipx = float(clip.get("x"))
    half, R2 = 7.5, 56.25
    got = bytearray(side_i * side_i)
    for i in range(len(pts) - 1):
        ax, ay = pts[i]
        bx, by = pts[i + 1]
        dx, dy = bx - ax, by - ay
        L2 = dx * dx + dy * dy
        X0 = max(int(min(ax, bx) - half), int(clipx), 0)
        X1 = min(int(max(ax, bx) + half) + 1, side_i - 1)
        Y0 = max(int(min(ay, by) - half) - 1, 0)
        Y1 = min(int(max(ay, by) + half) + 1, side_i - 1)
        for yy in range(Y0, Y1 + 1):
            for xx in range(X0, X1 + 1):
                u = ((xx - ax) * dx + (yy - ay) * dy) / L2
                u = 0 if u < 0 else (1 if u > 1 else u)
                qx, qy = ax + u * dx - xx, ay + u * dy - yy
                if qx * qx + qy * qy <= R2:
                    got[yy * side_i + xx] = 255
    for ax, ay in (pts[0], pts[-1]):                        # the round caps
        X0 = max(int(ax - half), int(clipx), 0)
        X1 = min(int(ax + half) + 1, side_i - 1)
        Y0 = max(int(ay - half) - 1, 0)
        Y1 = min(int(ay + half) + 1, side_i - 1)
        for yy in range(Y0, Y1 + 1):
            for xx in range(X0, X1 + 1):
                if (xx - ax) ** 2 + (yy - ay) ** 2 <= R2:
                    got[yy * side_i + xx] = 255
    inter = uni = 0
    for i in range(side_i * side_i):
        A = got[i] >= 128
        o = i * 4
        B = px[o + 3] >= 150 and px[o] >= 230 and px[o + 1] >= 230 and px[o + 2] >= 230
        uni += A or B
        inter += A and B
    iou = inter / uni
    assert iou >= sw_lo, (name, "svg vs png spiral IoU", round(iou, 4), sw_lo)
    return len(pts), iou

for name, floor in (("spiral-mark.svg", 0.85), ("spiral-logo-full.svg", 0.97)):
    n, iou = svg_iou(name, floor)
    print(f"{name}: {n} points, spiral IoU vs png {iou:.4f}")
print("svg checks passed")
PY

echo "--- ok: make_icons_test.sh"
