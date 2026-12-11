#!/usr/bin/env bash
# make-icons.sh - regenerate the design-system logo assets from the source
# logo (issue #46, design system D5, corrected: the grey-blue square is part
# of the logo).
#
#   scripts/make-icons.sh [output-dir]
#
# The only input is docs/assets/spiral-logo.png (774x774 RGBA, the original
# spiral). Output (default design/assets/):
#
#   spiral-logo-full.png   the full logo - white spiral plus the blue-grey
#                          square (#6B7690) - on transparent, square canvas,
#                          12 px padding; the spiral is drawn over the square
#   spiral-mark.png        the spiral alone: white-on-transparent mark,
#                          cropped to the spiral, 12 px padding, same 728
#                          square canvas as the full logo
#   spiral-mark-gold.png   the same mark in gold400 (#FFC21A)
#   spiral-mark-dark.png   the same mark in ground (#09090B)
#   spiral-mark.svg        the vector mark: one polyline path, round caps
#   spiral-logo-full.svg   the vector full logo: the polyline plus the square
#                          rectangle; both drawn straight from the spiral's
#                          geometry, no vectoriser needed
#   AppIcon.iconset/       the ten macOS iconset members: the full logo holds
#                          the plate except at 32 px and below, where the
#                          small sizes get the spiral-only mark (sips(1))
#   AppIcon.icns           the macOS app icon, via iconutil(1)
#
# The mark is extracted with alpha = clamp((min(R,G,B) - 170) / 85, 0, 1)
# per pixel, colour white: it keeps the white spiral and drops the grey
# construction square and the black background in one step. The full logo is
# painted from the logo's known geometry - centre (387, 386), Archimedean
# r = 23.6*theta + 12.05 px for theta in [-0.32, 16.34] rad clockwise on
# screen, 15 px stroke, round caps - over the square ring (outer box
# [123, 651) on both axes, 6 px stroke), and is verified against the source's
# own keyed spiral and square bands.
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
  sed -n '2,43p' "$0" | sed 's/^# \{0,1\}//'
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

masters="$(mktemp -d)"
trap 'rm -rf "$masters"' EXIT

export SPIRAL_SOURCE="$SOURCE"
export SPIRAL_OUT="$out"
export SPIRAL_MASTERS="$masters"

# ---------------------------------------------------------------------------
# 1) Marks, the full logo, both icon masters and the SVGs - stdlib Python.
# ---------------------------------------------------------------------------
python3 - <<'PY'
import math, os, struct, zlib

SOURCE = os.environ["SPIRAL_SOURCE"]
OUT    = os.environ["SPIRAL_OUT"]
MASTERS= os.environ["SPIRAL_MASTERS"]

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
            for i in range(stride):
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
if (W, H) != (774, 774):
    die(f"the source is {W}x{H}, expected 774x774")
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


def placement(bw, bh):
    """mark-canvas rule: a square canvas, at least 12 px on every side."""
    if bw >= bh:
        return bw + 24, 12, 12 + (bw - bh) // 2
    return bh + 24, 12 + (bh - bw) // 2, 12


CANVAS, MOX, MOY = placement(bw, bh)


def square_canvas(side, w_c, h_c, src, ox, oy):
    """a crop of straight-alpha RGBA placed on a transparent square canvas"""
    buf = bytearray(side * side * 4)
    for y in range(h_c):
        base = ((y + oy) * side + ox) * 4
        crow = y * w_c
        for x in range(w_c):
            o = base + x * 4
            s = (crow + x) * 4
            buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = src[s], src[s + 1], src[s + 2], src[s + 3]
    return buf


def mark_rgba(col):
    """the keyed spiral crop in one flat colour on the mark canvas"""
    r, g, b = col
    src = bytearray(bw * bh * 4)
    for i in range(bw * bh):
        a = crop[i]
        if a:
            src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3] = r, g, b, a
    return square_canvas(CANVAS, bw, bh, src, MOX, MOY)


# --- 2. the three mark PNGs (square canvas, 12 px padding) -------------------
WHITE = (255, 255, 255)
GOLD   = (255, 194, 26)   # token gold400 #FFC21A
GROUND = (9, 9, 11)       # token ground   #09090B

png_encode(os.path.join(OUT, "spiral-mark.png"), CANVAS, CANVAS, mark_rgba(WHITE))
png_encode(os.path.join(OUT, "spiral-mark-gold.png"), CANVAS, CANVAS, mark_rgba(GOLD))
png_encode(os.path.join(OUT, "spiral-mark-dark.png"), CANVAS, CANVAS, mark_rgba(GROUND))

# --- 3. the full logo, painted from the known geometry -----------------------
CX, CY = 387.0, 386.0
TH0, TH1 = -0.32, 16.34
SLOPE, INTR = 23.6, 12.05
STROKE = 15.0
RING_PATH = (126.0, 648.0)     # stroke centre; the outer box is [123, 651)
RING_SW = 6.0
SQUARE = (107, 118, 144)       # #6B7690

# the spiral's centreline
N_SEG = 6800
step = (TH1 - TH0) / N_SEG
pts = []
for i in range(N_SEG + 1):
    t = TH0 + step * i
    r = SLOPE * t + INTR
    pts.append((CX + r * math.cos(t), CY + r * math.sin(t)))
# the SVG polyline: coarser, one point per 0.01 rad, with the exact ends
STEPS_S = int(round((TH1 - TH0) * 100))
svg_pts = []
for i in range(STEPS_S + 1):
    t = TH0 + i * 0.01 if i < STEPS_S else TH1
    r = SLOPE * t + INTR
    svg_pts.append((CX + r * math.cos(t), CY + r * math.sin(t)))


def cover_of(dist, half):
    """1-px anti-alias ramp of a stroke of width 2*half at distance dist"""
    v = half + 0.5 - (dist if dist >= 0 else -dist)
    return 0 if v < 0 else (1 if v > 1 else v)


sp_cov = bytearray(W * H)
half_s = STROKE / 2.0
hs2 = half_s * half_s
for i in range(N_SEG):
    ax, ay = pts[i]
    bx, by = pts[i + 1]
    dx, dy = bx - ax, by - ay
    L2 = dx * dx + dy * dy
    X0 = max(0, int(min(ax, bx) - half_s) - 1)
    X1 = min(W - 1, int(max(ax, bx) + half_s) + 2)
    Y0 = max(0, int(min(ay, by) - half_s) - 1)
    Y1 = min(H - 1, int(max(ay, by) + half_s) + 2)
    for yy in range(Y0, Y1 + 1):
        roww = yy * W
        for xx in range(X0, X1 + 1):
            if L2:
                u = ((xx - ax) * dx + (yy - ay) * dy) / L2
                u = 0 if u < 0 else (1 if u > 1 else u)
                px = ax + u * dx - xx
                py = ay + u * dy - yy
            else:
                px, py = ax - xx, ay - yy
            d2 = px * px + py * py
            if d2 <= hs2:
                c = cover_of(math.sqrt(d2), half_s)
                if c > sp_cov[roww + xx] / 255.0:
                    sp_cov[roww + xx] = int(c * 255 + 0.5)

sq_cov = bytearray(W * H)
p0, p1 = RING_PATH
half_r = RING_SW / 2.0
for yy in range(int(p0 - half_r) - 1, int(p1 + half_r) + 2):
    for xx in range(int(p0 - half_r) - 1, int(p1 + half_r) + 2):
        dod = max(p0 - xx, xx - p1, p0 - yy, yy - p1)
        did = min(xx - p0, p1 - xx, yy - p0, p1 - yy)
        d = did if dod < 0 else -dod
        c = cover_of(d, half_r)
        if c:
            a = int(c * 255 + 0.5)
            if a > sq_cov[yy * W + xx]:
                sq_cov[yy * W + xx] = a

# the spiral is drawn over the square (the same order as the source logo)
full_src = bytearray(W * H * 4)
for i in range(W * H):
    a1 = sq_cov[i] / 255.0
    a2 = sp_cov[i] / 255.0
    if a1 == 0.0 and a2 == 0.0:
        continue
    ao = a2 + a1 * (1.0 - a2)
    o = i * 4
    for c in range(3):
        # straight-alpha source-over: premultiply, blend, then divide out
        p = WHITE[c] * a2 + SQUARE[c] * a1 * (1.0 - a2)
        full_src[o + c] = int(p / ao + 0.5)
    full_src[o + 3] = int(ao * 255 + 0.5)

fx0 = fy0 = 1 << 30
fx1 = fy1 = -(1 << 30)
for i in range(W * H):
    if full_src[i * 4 + 3]:
        y, x = divmod(i, W)
        if x < fx0: fx0 = x
        if x > fx1: fx1 = x
        if y < fy0: fy0 = y
        if y > fy1: fy1 = y
fbw, fbh = fx1 - fx0 + 1, fy1 - fy0 + 1
FCANVAS, FOX, FOY = placement(fbw, fbh)
fsrc = bytearray(fbw * fbh * 4)
for y in range(fbh):
    srow = (fy0 + y) * W + fx0
    fsrc[y * fbw * 4:(y + 1) * fbw * 4] = full_src[srow * 4:(srow + fbw) * 4]
full_canvas = square_canvas(FCANVAS, fbw, fbh, fsrc, FOX, FOY)
png_encode(os.path.join(OUT, "spiral-logo-full.png"), FCANVAS, FCANVAS, full_canvas)

# --- 4. the vector assets, drawn from the same geometry ----------------------
def poly_path(shift_x, shift_y):
    d = ["M%.1f %.1f" % (svg_pts[0][0] + shift_x, svg_pts[0][1] + shift_y)]
    d += ["%.1f %.1f" % (p[0] + shift_x, p[1] + shift_y) for p in svg_pts[1:]]
    return d[0] + " " + " ".join(d[1:])


def svg_text(with_ring, side, sx, sy):
    ring = ""
    if with_ring:
        ring = ('<rect x="%.1f" y="%.1f" width="522" height="522" fill="none" '
                'stroke="#6B7690" stroke-width="6"/>\n'
                % (p0 + sx, p0 + sy))
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="%d" '
        'viewBox="0 0 %d %d">\n'
        '<defs><clipPath id="s"><rect x="%.1f" y="0" width="%.1f" height="%d"/>'
        '</clipPath></defs>\n'
        '<g clip-path="url(#s)">\n'
        '%s'
        '<path d="%s" fill="none" stroke="#FFFFFF" stroke-width="15" '
        'stroke-linecap="round" stroke-linejoin="round"/>\n'
        '</g>\n</svg>\n'
        % (side, side, side, side,
           sx, side - sx, side, ring, poly_path(sx, sy))
    )


def write_text(path, text):
    with open(path, "w") as fh:
        fh.write(text)


write_text(os.path.join(OUT, "spiral-mark.svg"),
           svg_text(False, CANVAS, MOX - x0, MOY - y0))
write_text(os.path.join(OUT, "spiral-logo-full.svg"),
           svg_text(True, FCANVAS, FOX - fx0, FOY - fy0))

# --- 5. the 1024 px macOS masters --------------------------------------------
S, RAD = 1024, 229              # corner radius ~= 22.4 % of the size
TARGET = 635                    # the content's long side at ~62 % of the icon
GROUND_0 = (9, 9, 11)           # token ground  #09090B, top-left
GROUND_1 = (5, 5, 6)            #                 to #050506, bottom-right
BORDER = (42, 42, 49)           # token border  #2A2A31, 1 px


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


def plate():
    buf = bytearray(S * S * 4)
    GDEN = 2.0 * (S - 1)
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
                buf[o], buf[o + 1], buf[o + 2], buf[o + 3] = c0, c1, c2, 255
    return buf


def scaled_rgba(src, w, h):
    """bilinear resize of a straight-alpha RGBA crop to the target box"""
    k = TARGET / (w if w >= h else h)
    tw, th = round(w * k), round(h * k)
    out = bytearray(tw * th * 4)
    sx_scale, sy_scale = w / tw, h / th
    for ty in range(th):
        sy = (ty + 0.5) * sy_scale - 0.5
        yy = int(sy)
        yy = 0 if yy < 0 else (h - 1 if yy > h - 1 else yy)
        yy2 = yy + 1 if yy + 1 < h else h - 1
        fy = sy - yy
        r0, r1 = yy * w * 4, yy2 * w * 4
        for tx in range(tw):
            sx = (tx + 0.5) * sx_scale - 0.5
            xx = int(sx)
            xx = 0 if xx < 0 else (w - 1 if xx > w - 1 else xx)
            xx2 = xx + 1 if xx + 1 < w else w - 1
            fx = sx - xx
            o = (ty * tw + tx) * 4
            for c in range(4):
                a00, a10 = src[r0 + xx * 4 + c], src[r0 + xx2 * 4 + c]
                a01, a11 = src[r1 + xx * 4 + c], src[r1 + xx2 * 4 + c]
                top = a00 + (a10 - a00) * fx
                bot = a01 + (a11 - a01) * fx
                out[o + c] = int(top + (bot - top) * fy + 0.5)
    return tw, th, out


def over_plate(plate_buf, small):
    """paste a straight-alpha image centred on the plate"""
    tw, th, small = small
    mx0, my0 = (S - tw) // 2, (S - th) // 2
    for ty in range(th):
        y = my0 + ty
        for tx in range(tw):
            o = ((y * S + mx0 + tx) * 4)
            s = (ty * tw + tx) * 4
            a = small[s + 3]
            if a:
                f = a / 255.0
                for c in range(3):
                    plate_buf[o + c] = int(plate_buf[o + c]
                                           + (small[s + c] - plate_buf[o + c]) * f + 0.5)
    return plate_buf


# the small-size content: the keyed spiral crop, flat white
mark_src = bytearray(bw * bh * 4)
for i in range(bw * bh):
    a = crop[i]
    if a:
        mark_src[i * 4], mark_src[i * 4 + 1], mark_src[i * 4 + 2], mark_src[i * 4 + 3] = \
            WHITE[0], WHITE[1], WHITE[2], a

m_full = over_plate(plate(), scaled_rgba(fsrc, fbw, fbh))
m_mark = over_plate(plate(), scaled_rgba(mark_src, bw, bh))
png_encode(os.path.join(MASTERS, "appicon-full.png"), S, S, m_full)
png_encode(os.path.join(MASTERS, "appicon-mark.png"), S, S, m_mark)

# --- 6. self-checks of what was just written ---------------------------------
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


def iou_of(a, b):
    inter = uni = 0
    for i in range(W * H):
        A = a[i] >= 128
        B = b[i] >= 128
        uni += A or B
        inter += A and B
    return 0.0 if not uni else inter / uni


# the keyed bands of the same source (spiral as above; the square band keys the
# blue-grey hue so the black ground, the #1C222D frame and the white line drop)
sq_band = bytearray(W * H)
for i in range(W * H):
    o = i * BPP
    r, g, b = SRC[o], SRC[o + 1], SRC[o + 2]
    m = min(r, g, b)
    if 50 <= m <= 166 and b - r >= 14:
        sq_band[i] = min(255, (m - 50) * 255 // 57)
all_band = bytearray(W * H)
for i in range(W * H):
    all_band[i] = alpha[i] if alpha[i] > sq_band[i] else sq_band[i]
ring_vis = bytearray(W * H)
for i in range(W * H):
    ring_vis[i] = sq_cov[i] if (sq_cov[i] >= 128 and sp_cov[i] < 128) else 0
comp_drawn = bytearray(W * H)
for i in range(W * H):
    comp_drawn[i] = 255 if (sp_cov[i] >= 128 or sq_cov[i] >= 128) else 0
IOU_SPIRAL = iou_of(sp_cov, alpha)
IOU_SQUARE = iou_of(ring_vis, sq_band)
IOU_ALL    = iou_of(comp_drawn, all_band)
for name, got, floor in (("spiral", IOU_SPIRAL, 0.86), ("square", IOU_SQUARE, 0.75),
                         ("composite", IOU_ALL, 0.85)):
    if got < floor:
        die(f"the drawn {name} diverges from the source (IoU {got:.4f} < {floor})")

cw, ch, cbpp, fpx = png_decode(os.path.join(OUT, "spiral-logo-full.png"))
if (cw, ch, cbpp) != (FCANVAS, FCANVAS, 4):
    die(f"spiral-logo-full.png: {cw}x{ch}bpp{cbpp}, expected {FCANVAS}x{FCANVAS} RGBA")
for cx in (0, 1, cw - 2, cw - 1):
    for cy in (0, 1, ch - 2, ch - 1):
        if fpx[(cy * cw + cx) * 4 + 3]:
            die(f"spiral-logo-full.png: corner ({cx},{cy}) is not transparent")
ring_count = 0
for y in range(ch):
    row = y * cw
    for x in range(cw):
        o = (row + x) * 4
        if fpx[o + 3] == 255 and (fpx[o], fpx[o + 1], fpx[o + 2]) == SQUARE:
            ring_count += 1
if not ring_count:
    die("spiral-logo-full.png: the square is missing")
lo, hi = round(cw * 0.4), round(cw * 0.6)
centre = 0
for y in range(lo, hi + 1):
    row = y * cw
    for x in range(lo, hi + 1):
        o = (row + x) * 4
        if fpx[o + 3]:
            if (fpx[o], fpx[o + 1], fpx[o + 2]) != WHITE:
                die(f"spiral-logo-full.png: a white-line pixel came out as "
                    f"({fpx[o]},{fpx[o+1]},{fpx[o+2]})")
            centre += 1
if not centre:
    die("spiral-logo-full.png: the central region is empty")

mw, mh, mbpp, mpx = png_decode(os.path.join(MASTERS, "appicon-full.png"))
mw2, mh2, mbpp2, mpx2 = png_decode(os.path.join(MASTERS, "appicon-mark.png"))
if (mw, mh, mbpp) != (S, S, 4) or (mw2, mh2, mbpp2) != (S, S, 4):
    die(f"appicon masters: {mw}x{mh} and {mw2}x{mh2}, expected {S}x{S} RGBA")
for cx in (0, 1, S - 2, S - 1):
    for cy in (0, 1, S - 2, S - 1):
        if mpx[(cy * mw + cx) * 4 + 3]:
            die(f"appicon master: corner ({cx},{cy}) is not transparent")
for px in (mpx, mpx2):
    for cx in (S // 2 - 1, S // 2):
        for cy in (S // 2 - 1, S // 2):
            if px[(cy * mw + cx) * 4 + 3] != 255:
                die("appicon master: the centre is not on the ground plate")

print(f"ok   spiral-mark.png       {check_mark('spiral-mark.png', WHITE)}")
print(f"ok   spiral-mark-gold.png  {check_mark('spiral-mark-gold.png', GOLD)}")
print(f"ok   spiral-mark-dark.png  {check_mark('spiral-mark-dark.png', GROUND)}")
print(f"ok   spiral-logo-full.png  {FCANVAS}x{FCANVAS}, corners transparent, "
      f"square present ({ring_count} px), centre populated ({centre} px)")
print(f"info full logo vs source bands: spiral IoU {IOU_SPIRAL:.4f}, "
      f"square IoU {IOU_SQUARE:.4f}, composite IoU {IOU_ALL:.4f}")
print(f"ok   spiral-mark.svg       one polyline, {len(svg_pts)} points, round caps")
print(f"ok   spiral-logo-full.svg  the polyline plus the square rectangle")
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
# 2) macOS icon set - sips and iconutil, both skipped off macOS.
# ---------------------------------------------------------------------------
if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  iset="$out/AppIcon.iconset"
  rm -rf "$iset"
  mkdir -p "$iset"
  # the full logo holds the plate down to 32 px; below that the spiral alone
  entries=(
    "icon_16x16.png:16:mark"     "icon_16x16@2x.png:32:mark"
    "icon_32x32.png:32:mark"     "icon_32x32@2x.png:64:full"
    "icon_128x128.png:128:full"  "icon_128x128@2x.png:256:full"
    "icon_256x256.png:256:full"  "icon_256x256@2x.png:512:full"
    "icon_512x512.png:512:full"  "icon_512x512@2x.png:1024:full"
  )
  for e in "${entries[@]}"; do
    IFS=':' read -r name size kind <<<"$e"
    sips -z "$size" "$size" "$masters/appicon-$kind.png" --out "$iset/$name" >/dev/null
  done
  rm -f "$out/AppIcon.icns"
  iconutil -c icns "$iset" -o "$out/AppIcon.icns"

  # the icns must reopen and hold every member again (iconutil roundtrip)
  rt="$(dirname "$masters")/roundtrip.iconset"
  rm -rf "$rt"
  iconutil -c iconset "$out/AppIcon.icns" -o "$rt"
  for e in "${entries[@]}"; do
    IFS=':' read -r name size _ <<<"$e"
    f="$rt/$name"
    [ -f "$f" ] || { echo "make-icons.sh: roundtrip lost $name" >&2; exit 2; }
    w="$(sips -g pixelWidth "$f" 2>/dev/null | awk '/pixelWidth/{print $2}')"
    h="$(sips -g pixelHeight "$f" 2>/dev/null | awk '/pixelHeight/{print $2}')"
    if [ "$w" != "$size" ] || [ "$h" != "$size" ]; then
      echo "make-icons.sh: roundtrip $name is ${w}x${h}, expected ${size}x${size}" >&2
      exit 2
    fi
  done
  echo "ok   AppIcon.iconset     10 members via sips (3 spiral-only below 33 px)"
  echo "ok   AppIcon.icns         every size, verified with an iconutil roundtrip"
else
  echo "warn sips/iconutil not found - skipping AppIcon.iconset and AppIcon.icns (needs macOS)"
fi
