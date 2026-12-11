# Spiral logo assets

Everything here is generated from the original spiral,
[`docs/assets/spiral-logo.png`](../../docs/assets/spiral-logo.png) (774x774
RGBA: a white spiral on black, plus a thin grey construction square that is
not part of the logo). Regenerate with:

    scripts/make-icons.sh [output-dir]

The script is the only source of these files; one run writes all of them, a
second run on the same machine writes identical bytes. It adds no dependency:
the PNG codec and all painting are standard-library Python; `sips` and
`iconutil` (macOS built-ins) build the icon set. `scripts/tests/make_icons_test.sh`
covers both.

## Files

| File | What it is |
| --- | --- |
| `spiral-mark.png` | The mark: white-on-transparent, 728x728. The spiral's bounding box (704x634) centred on the square canvas with 12 px padding on every side. |
| `spiral-mark-gold.png` | Same size and alpha, the mark in the `gold400` token (`#FFC21A`), for dark backgrounds. |
| `spiral-mark-dark.png` | Same size and alpha, the mark in the `ground` token (`#09090B`), for light backgrounds. |
| `spiral-mark.svg` | Vector mark (only when `potrace` is on PATH; it was not on the machine this README was generated with, so no SVG shipped — the script skips it rather than adding a dependency). |
| `AppIcon.iconset/` | The ten macOS iconset members (16, 32, 128, 256, 512 and `@2x` of each, sips-resized from a 1024 master). |
| `AppIcon.icns` | The app icon, `iconutil -c icns` over the iconset; reopened and size-checked on every generation. |

## How the mark is extracted

Per pixel, `alpha = clamp((min(R, G, B) - 170) / 85, 0, 1)`, colour white.
The white spiral (min = 255) keeps full alpha, while the grey construction
square (min about 107) and the black ground (min = 0) drop out, so no trace
of the square survives. The spiral's outer curve touches the left edge of
the source; the mark keeps 12 px of transparent padding around the cropped
curve, so the tangent point reads as intentional, not clipped.

## How the app icon is built

A 1024 master: a near-black rounded square (a `ground` `#09090B` to
`#050506` diagonal, corner radius 229 ~= 22.4% of the size, 1 px `border`
`#2A2A31` ring) with the mark scaled to 635 px (about 62% of the width) and
centred, filled with a gold diagonal (`gold100` `#FFE08A` top-left to
`gold500` `#F5A800` bottom-right). `sips` derives the ten iconset sizes from
the master; `iconutil` packs them into `AppIcon.icns`. sips/iconutil missing
(off macOS) skips the icon steps with a warning; the `.icns` step therefore
needs macOS, the PNGs do not.

Bundling the icon into the app bundle is issue ADR-0001 A7 (#32),
`scripts/bundle-macos.sh` — kept out of scope here.
