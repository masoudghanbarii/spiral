#!/usr/bin/env python3
"""Export the Flow loader as an animated GIF and a transparent animated PNG.

The shape and the timing follow rust/crates/spiral-gpui/src/kit/loader.rs.
Usage: export-flow-loader.py OUTPUT_DIR (needs Pillow).
"""

import math
import sys
from concurrent.futures import ProcessPoolExecutor

from PIL import Image, ImageDraw

SIZE, SS, N = 512, 3, 80
TAU = math.tau
TO = 2.72 * TAU
FROM = 0.35
TIP = 0.6 * TAU
GROUND = (9, 9, 11)
INK = (244, 241, 234)


def smooth(v, a, b):
    v = min(1, max(0, (v - a) / (b - a)))
    return v * v * (3 - 2 * v)


def mask(k):
    big = SIZE * SS
    im = Image.new("L", (big, big), 0)
    d = ImageDraw.Draw(im)
    w = 0.05 * big
    steps = 900
    for i in range(steps + 1):
        u = i / steps
        s = smooth(u, 0, 0.25) * (1 - smooth(u, 0.68, 1))
        th = FROM + (TO - FROM) * u
        r = 0.465 * big * th / TO
        q = th - TO + TIP - k / N * TAU
        x, y = big / 2 + r * math.cos(q), big / 2 + r * math.sin(q)
        d.ellipse((x - w / 2, y - w / 2, x + w / 2, y + w / 2), fill=round(255 * s))
    return im.resize((SIZE, SIZE), Image.LANCZOS)


if __name__ == "__main__":
    out = sys.argv[1]
    with ProcessPoolExecutor(6) as p:
        ms = list(p.map(mask, range(N)))
    pal = [round(g + (i - g) * v / 63) for v in range(64) for g, i in zip(GROUND, INK)]
    fr = []
    for m in ms:
        f = m.point(lambda v: round(v * 63 / 255)).convert("L")
        f = Image.frombytes("P", m.size, f.tobytes())
        f.putpalette(pal)
        fr.append(f)
    fr[0].save(
        out + "/spiral-flow.gif",
        save_all=True,
        append_images=fr[1:],
        duration=20,
        loop=0,
        optimize=False,
    )
    rg = []
    for m in ms[::2]:
        f = Image.new("RGBA", m.size, INK + (0,))
        f.putalpha(m)
        rg.append(f)
    rg[0].save(
        out + "/spiral-flow-transparent.png",
        save_all=True,
        append_images=rg[1:],
        duration=40,
        loop=0,
    )
