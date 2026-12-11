#!/usr/bin/env bash
# make-icons.sh - regenerate the design-system logo assets from the source
# logo (issue #46, design system D5).
#
#   scripts/make-icons.sh [output-dir]
#
# The only input is docs/assets/spiral-logo.png (774x774 RGBA, the original
# spiral). Output (default design/assets/):
#
#   spiral-mark.png        white-on-transparent mark, cropped to the spiral,
#                          12 px padding, square canvas
#   spiral-mark-gold.png   the same mark in gold400 (#FFC21A)
#   spiral-mark-dark.png   the same mark in ground (#09090B)
#   spiral-mark.svg        vector mark, only when potrace(1) is on PATH
#   AppIcon.iconset/       the ten macOS iconset members, via sips(1)
#   AppIcon.icns           the macOS app icon, via iconutil(1)
#
# The mark is extracted with alpha = clamp((min(R,G,B) - 170) / 85, 0, 1)
# per pixel, colour white: it keeps the white spiral and drops the grey
# construction square and the black background in one step.
#
# Everything is derived, so two runs on one machine write identical bytes.
# The PNG codec and all painting are standard-library Python (no dependency);
# sips and iconutil are macOS built-ins and are skipped with a warning where
# they are missing (e.g. Linux, see scripts/bundle-macos.sh). The .icns step
# therefore needs macOS; the PNGs do not.
#
# Not in scope: bundling the icon into the app bundle (ADR-0001 A7).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SOURCE="$ROOT/docs/assets/spiral-logo.png"

usage() { # usage, then exit 2 (scripts/bundle-macos.sh style)
  sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

[ "$#" -le 1 ] || usage

case "${1-}" in
  "") out="$ROOT/design/assets" ;;
  -h|--help|-u|--usage) usage ;;
  -*) usage ;;
  *) out="$1" ;;
esac

[ -f "$SOURCE" ] || { echo "make-icons.sh: missing $SOURCE" >&2; exit 2; }
mkdir -p "$out"

master="$(mktemp -d)/appicon-1024.png"
pbm="$(mktemp -d)/spiral-mark.pbm"
trap 'rm -rf "$(dirname "$master")" "$(dirname "$pbm")"' EXIT

export SPIRAL_SOURCE="$SOURCE"
export SPIRAL_OUT="$out"
export SPIRAL_MASTER="$master"
export SPIRAL_PBM="$pbm"

# ---------------------------------------------------------------------------
# 1) Marks, the master icon and the potrace input - standard-library Python.
# ---------------------------------------------------------------------------
python3 - <<'PY'
import os, struct, sys, zlib

SOURCE = os.environ["SPIRAL_SOURCE"]
OUT    = os.environ["SPIRAL_OUT"]
MASTER = os.environ["SPIRAL_MASTER"]
PBM    = os.environ["SPIRAL_PBM"]

SIG = bytes((137, 80, 78, 71, 13, 10, 26, 10))


def die(msg):
    raise SystemExit("make-icons.sh: " + msg)


def png_decode(path):
    """PNG -> (w, h, bpp, packed RGB/RGBA rows), 8-bit truecolour only."""
    with open(path, "rb") as fh:
        data = fh.read()
    if data[:8] != SIG:
        die(f"{path}: not a PNG")
    w = h = bpp = None
    idat = []
    pos = 8
    while pos + 8 <= len(data):
        (ln,) = struct.unpack_from(">I", data, pos)
        typ = data[pos + 4:pos + 8]
        body = data[pos + 8:pos + 8 + ln]
        pos += 12 + ln
        if typ == b"IHDR":
            w, h, depth, ctype, comp, filt, il = struct.unpack(">IIBBBBB", body)
            if depth != 8 or comp != 0 or filt != 0 or il != 0:
                die(f"{path}: unsupported PNG layout (depth={depth}, il={il})")
            if ctype not in (2, 6):
                die(f"{path}: unsupported colour type {ctype}")
            bpp = 4 if ctype == 6 else 3
        elif typ == b"IDAT":
            idat.append(body)
        elif typ == b"IEND":
            break
    if w is None:
        die(f"{path}: no IHDR")
    raw = zlib.decompress(b"".join(idat))
    stride = w * bpp
    if len(raw) != (stride + 1) * h:
        die(f"{path}: unexpected raw length")
    out = bytearray(h * stride)
    prev = bytearray(stride)
    p = 0
    for y in range(h):
        f = raw[p]
        p += 1
        line = bytearray(raw[p:p + stride])
        p += stride
        if f == 1:                                    # Sub
            for i in range(bpp, stride):
                line[i] = (line[i] + line[i - bpp]) & 255
        elif f == 2:                                  # Up
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 255
        elif f == 3:                                  # Average
            for i in range(bpp):
                line[i] = (line[i] + (prev[i] >> 1)) & 255
            for i in range(bpp, stride):
                line[i] = (line[i] + ((line[i - bpp] + prev[i]) >> 1)) & 255
        elif f == 4:                                  # Paeth
            for i in range(bpp):
                line[i] = (line[i] + prev[i]) & 255
            for i in range(bpp, stride):
                a, b, c = line[i - bpp], prev[i], prev[i - bpp]
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                pred = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pred) & 255
        elif f != 0:
            die(f"{path}: bad row filter {f}")
        out[y * stride:(y + 1) * stride] = line
        prev = line
    return w, h, bpp, bytes(out)


def png_encode(path, w, h, rgba):
    """RGBA rows -> PNG, every row filter 0, zlib level 9 (deterministic)."""
    stride = w * 4
    rows = bytearray()
    for y in range(h):
        rows.append(0)
        rows += rgba[y * stride:(y + 1) * stride]

    def chunk(typ, body):
        head = struct.pack(">I4s", len(body), typ)
        return head + body + struct.pack(">I", zlib.crc32(typ + body) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    with open(path, "wb") as fh:
        fh.write(SIG)
        fh.write(chunk(b"IHDR", ihdr))
        fh.write(chunk(b"IDAT", zlib.compress(bytes(rows), 9)))
        fh.write(chunk(b"IEND", b""))


# --- 1. source -> mark alpha ------------------------------------------------
# alpha = clamp((min(R,G,B) - 170) / 85, 0, 1); 255/85 is exactly 3, so the
# per-pixel byte is 3 * (min - 170) clamped to 0..255, with no rounding.
W, H, BPP, SRC = png_decode(SOURCE)
alpha = bytearray(W * H)
for i in range(W * H):
    o = i * BPP
    r, g, b = SRC[o], SRC[o + 1], SRC[o + 2]
    m = r if r < g else g
    if b < m:
        m = b
    t = m - 170
    if t > 0:
        # the white spiral is 255; the grey square is 107 and the black
        # ground is 0, so both drop out
        alpha[i] = 255 if t >= 85 else t * 3

x0 = y0 = 1 << 30
x1 = y1 = -(1 << 30)
for y in range(H):
    row = y * W
    for x in range(W):
        if alpha[row + x]:
            if x < x0: x0 = x
            if x > x1: x1 = x
            if y < y0: y0 = y
            if y > y1: y1 = y
if x1 < 0:
    die("the source holds no mark: alpha extraction is empty")
bw, bh = x1 - x0 + 1, y1 - y0 + 1
crop = bytearray(bw * bh)
for y in range(bh):
    srow = (y0 + y) * W + x0
    crop[y * bw:(y + 1) * bw] = alpha[srow:srow + bw]

# --- 2. the three mark PNGs (square canvas, 12 px padding) -------------------
def mark(size, ox, oy, w_c, h_c, src_alpha, col):
    buf = bytearray(size * size * 4)
    for y in range(h_c):
        base = ((y + oy) * size + ox) * 4
        crow = y * w_c
        for x in range(w_c):
            a = src_alpha[crow + x]
            if a:
                o = base + x * 4
                buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = *col, a
    return buf


if bw >= bh:
    CANVAS, ox, oy = bw + 24, 12, 12 + (bw - bh) // 2
else:
    CANVAS, ox, oy = bh + 24, 12 + (bh - bw) // 2, 12


def mark_rgba(col):
    return mark(CANVAS, ox, oy, bw, bh, crop, col)


WHITE = (255, 255, 255)
GOLD  = (255, 194, 26)   # token gold400 #FFC21A
GROUND = (9, 9, 11)      # token ground   #09090B

png_encode(os.path.join(OUT, "spiral-mark.png"), CANVAS, CANVAS, mark_rgba(WHITE))
png_encode(os.path.join(OUT, "spiral-mark-gold.png"), CANVAS, CANVAS, mark_rgba(GOLD))
png_encode(os.path.join(OUT, "spiral-mark-dark.png"), CANVAS, CANVAS, mark_rgba(GROUND))

# --- 3. potrace input (P4 bitmap of the >=50% alpha mask) --------------------
rowpad = (CANVAS + 7) // 8
bits = bytearray(rowpad * CANVAS)            # same canvas and offsets as the PNGs
for y in range(bh):
    crow = y * bw
    for x in range(bw):
        if crop[crow + x] >= 128:
            bits[(y + oy) * rowpad + ((x + ox) >> 3)] |= 128 >> ((x + ox) & 7)
with open(PBM, "wb") as fh:
    fh.write(b"P4\n%d %d\n" % (CANVAS, CANVAS))
    fh.write(bytes(bits))

# --- 4. the 1024 px macOS master icon ----------------------------------------
S, RAD = 1024, 229          # radius ~= 22.4 % of the size
TARGET = 635                # the mark at ~62 % of the icon width
GROUND_0 = (9, 9, 11)       # token ground  #09090B, top-left
GROUND_1 = (5, 5, 6)        #                 to #050506, bottom-right
BORDER = (42, 42, 49)       # token border  #2A2A31, 1 px
GOLD_0 = (255, 224, 138)    # token gold100 #FFE08A, top-left
GOLD_1 = (245, 168, 0)      # token gold500 #F5A800, bottom-right


def inside(x, y, bx0, by0, bx1, by1, rad):
    """Rounded-rect membership for the inclusive box, radius rad."""
    if x < bx0 or x > bx1 or y < by0 or y > by1:
        return 0
    X0, X1, Y0, Y1 = bx0 + rad, bx1 - rad, by0 + rad, by1 - rad
    if X0 <= x <= X1 or Y0 <= y <= Y1:
        return 1
    dx = X0 - x if x < X0 else (x - X1 if x > X1 else 0)
    dy = Y0 - y if y < Y0 else (y - Y1 if y > Y1 else 0)
    return 1 if dx * dx + dy * dy <= rad * rad else 0


# the mark, bilinear-scaled from the tightbbox to the target box
k = TARGET / (bw if bw >= bh else bh)
tw = round(bw * k)
th = round(bh * k)
small = bytearray(tw * th)
sx_scale, sy_scale = bw / tw, bh / th
for ty in range(th):
    sy = (ty + 0.5) * sy_scale - 0.5
    yy = int(sy)
    yy = 0 if yy < 0 else (bh - 1 if yy > bh - 1 else yy)
    yy2 = yy + 1 if yy + 1 < bh else bh - 1
    fy = sy - yy
    r0, r1 = yy * bw, yy2 * bw
    for tx in range(tw):
        sx = (tx + 0.5) * sx_scale - 0.5
        xx = int(sx)
        xx = 0 if xx < 0 else (bw - 1 if xx > bw - 1 else xx)
        xx2 = xx + 1 if xx + 1 < bw else bw - 1
        fx = sx - xx
        a00, a10 = crop[r0 + xx], crop[r0 + xx2]
        a01, a11 = crop[r1 + xx], crop[r1 + xx2]
        top = a00 + (a10 - a00) * fx
        bot = a01 + (a11 - a01) * fx
        small[ty * tw + tx] = int(top + (bot - top) * fy + 0.5)

mx0, my0 = (S - tw) // 2, (S - th) // 2
DEN = (bw - 1) + (bh - 1)          # mark box gradient denominator
GDEN = 2.0 * (S - 1)               # canvas gradient denominator

icon = bytearray(S * S * 4)
for y in range(S):
    row = y * S
    for x in range(S):
        o = (row + x) * 4
        if inside(x, y, 0, 0, S - 1, S - 1, RAD):
            t = (x + y) / GDEN
            c0, c1, c2 = (int(GROUND_0[c] + (GROUND_1[c] - GROUND_0[c]) * t + 0.5)
                          for c in range(3))
            if not inside(x, y, 1, 1, S - 2, S - 2, RAD - 1):
                c0, c1, c2 = BORDER
            icon[o], icon[o + 1], icon[o + 2], icon[o + 3] = c0, c1, c2, 255

for ty in range(th):
    y = my0 + ty
    for tx in range(tw):
        x = mx0 + tx
        a = small[ty * tw + tx]
        if a:
            t = ((tx + ty) / DEN) if DEN else 0.0
            r = GOLD_0[0] + (GOLD_1[0] - GOLD_0[0]) * t
            g = GOLD_0[1] + (GOLD_1[1] - GOLD_0[1]) * t
            b = GOLD_0[2] + (GOLD_1[2] - GOLD_0[2]) * t
            o = (y * S + x) * 4
            f = a / 255.0
            icon[o] = int(icon[o] + (r - icon[o]) * f + 0.5)
            icon[o + 1] = int(icon[o + 1] + (g - icon[o + 1]) * f + 0.5)
            icon[o + 2] = int(icon[o + 2] + (b - icon[o + 2]) * f + 0.5)

png_encode(MASTER, S, S, icon)

# --- 5. self-check of what was just written ----------------------------------
def check_mark(name, colour):
    cw, ch, cbpp, px = png_decode(os.path.join(OUT, name))
    if (cw, ch, cbpp) != (CANVAS, CANVAS, 4):
        die(f"{name}: {cw}x{ch}bpp{cbpp}, expected {CANVAS}x{CANVAS} RGBA")
    c0, c1, c2 = colour
    for cx in (0, 1, cw - 2, cw - 1):
        for cy in (0, 1, ch - 2, ch - 1):
            if px[(cy * cw + cx) * 4 + 3]:
                die(f"{name}: corner ({cx},{cy}) is not transparent")
    lo, hi = round(CANVAS * 0.4), round(CANVAS * 0.6)
    centre = 0
    for y in range(lo, hi + 1):
        row = y * cw
        for x in range(lo, hi + 1):
            o = (row + x) * 4
            if px[o + 3]:
                if (px[o], px[o + 1], px[o + 2]) != (c0, c1, c2):
                    die(f"{name}: a {colour} pixel came out as "
                        f"({px[o]},{px[o+1]},{px[o+2]})")
                centre += 1
    if not centre:
        die(f"{name}: the central region is empty")
    return f"{cw}x{ch}, corners transparent, centre populated ({centre} px)"


mw, mh, mbpp, mpx = png_decode(MASTER)
if (mw, mh, mbpp) != (S, S, 4):
    die(f"appicon master: {mw}x{mh}, expected {S}x{S} RGBA")
for cx in (0, 1, S - 2, S - 1):
    for cy in (0, 1, S - 2, S - 1):
        if mpx[(cy * mw + cx) * 4 + 3]:
            die(f"appicon master: corner ({cx},{cy}) is not transparent")
for cx in (S // 2 - 1, S // 2):
    for cy in (S // 2 - 1, S // 2):
        if mpx[(cy * mw + cx) * 4 + 3] != 255:
            die("appicon master: the centre is not on the ground plate")
print(f"ok   appicon master       {mw}x{mh}, corners transparent, centre on ground")


print(f"ok   spiral-mark.png       {check_mark('spiral-mark.png', WHITE)}")
print(f"ok   spiral-mark-gold.png  {check_mark('spiral-mark-gold.png', GOLD)}")
print(f"ok   spiral-mark-dark.png  {check_mark('spiral-mark-dark.png', GROUND)}")
edge = []
if x0 == 0:       edge.append("left")
if x1 == W - 1:   edge.append("right")
if y0 == 0:       edge.append("top")
if y1 == H - 1:   edge.append("bottom")
print("info source mark bbox "
      f"({x0},{y0})-({x1},{y1}) of {W}x{H}"
      + (", touches the " + " and ".join(edge) + " edge(s)" if edge else ""))
PY

# ---------------------------------------------------------------------------
# 2) Vector mark - only when potrace is installed, no hard dependency.
# ---------------------------------------------------------------------------
if command -v potrace >/dev/null 2>&1; then
  potrace -s -o "$out/spiral-mark.svg" "$pbm"
  echo "ok   spiral-mark.svg       potrace $(potrace --version 2>&1 | head -1 | cut -d' ' -f2 | cut -c1-8)"
else
  echo "warn potrace not found - skipping spiral-mark.svg (not installed, not added)"
fi

# ---------------------------------------------------------------------------
# 3, 4) macOS icon set - sips and iconutil, both skipped off macOS.
# ---------------------------------------------------------------------------
if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  iset="$out/AppIcon.iconset"
  rm -rf "$iset"
  mkdir -p "$iset"
  entries=(
    "icon_16x16.png:16"     "icon_16x16@2x.png:32"
    "icon_32x32.png:32"     "icon_32x32@2x.png:64"
    "icon_128x128.png:128"  "icon_128x128@2x.png:256"
    "icon_256x256.png:256"  "icon_256x256@2x.png:512"
    "icon_512x512.png:512"  "icon_512x512@2x.png:1024"
  )
  for e in "${entries[@]}"; do
    name="${e%%:*}" size="${e##*:}"
    sips -z "$size" "$size" "$master" --out "$iset/$name" >/dev/null
  done
  rm -f "$out/AppIcon.icns"
  iconutil -c icns "$iset" -o "$out/AppIcon.icns"

  # the icns must reopen and hold every member again (iconutil roundtrip)
  rt="$(dirname "$pbm")/roundtrip.iconset"
  rm -rf "$rt"
  iconutil -c iconset "$out/AppIcon.icns" -o "$rt"
  for e in "${entries[@]}"; do
    name="${e%%:*}" size="${e##*:}"
    f="$rt/$name"
    [ -f "$f" ] || { echo "make-icons.sh: roundtrip lost $name" >&2; exit 2; }
    w="$(sips -g pixelWidth "$f" 2>/dev/null | awk '/pixelWidth/{print $2}')"
    h="$(sips -g pixelHeight "$f" 2>/dev/null | awk '/pixelHeight/{print $2}')"
    if [ "$w" != "$size" ] || [ "$h" != "$size" ]; then
      echo "make-icons.sh: roundtrip $name is ${w}x${h}, expected ${size}x${size}" >&2
      exit 2
    fi
  done
  echo "ok   AppIcon.iconset     10 members via sips"
  echo "ok   AppIcon.icns         every size, verified with an iconutil roundtrip"
else
  echo "warn sips/iconutil not found - skipping AppIcon.iconset and AppIcon.icns (needs macOS)"
fi
