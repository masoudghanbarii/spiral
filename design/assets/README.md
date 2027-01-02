# Spiral logo assets

Everything here except the two `spiral-flow` files (see "The Flow loader"
below) is generated from the original spiral,
[`docs/assets/spiral-logo.png`](../../docs/assets/spiral-logo.png) (774x774
RGBA: a white spiral on black over a thin grey-blue square, which **is part
of the logo** - it is kept in every full-logo asset and in the app icon, and
dropped only where a size or context calls for the mark alone). Regenerate
with:

    scripts/make-icons.sh [output-dir]

The script is the only source of those files; one run writes all of them, a
second run on the same machine writes identical bytes. It adds no dependency:
the PNG codec and all painting are standard-library Python; `sips` and
`iconutil` (macOS built-ins) build the icon set. `scripts/tests/make_icons_test.sh`
covers both.

## Files

| File | What it is |
| --- | --- |
| `spiral-logo-full.png` | The full logo: the white spiral and the blue-grey square (`#6B7690`, 6 px stroke) on transparent, the spiral drawn over the square, square canvas with 12 px padding on every side. |
| `spiral-mark.png` | The mark: the spiral alone, white-on-transparent, 728x728. The spiral's bounding box (704x634) centred on the square canvas with 12 px padding on every side. |
| `spiral-mark-gold.png` | Same size and alpha, the mark in the `gold400` token (`#FFC21A`), for dark backgrounds. |
| `spiral-mark-dark.png` | Same size and alpha, the mark in the `ground` token (`#09090B`), for light backgrounds. |
| `spiral-mark.svg` | The vector mark: one polyline path (a point every 0.01 rad), round caps, 15 px stroke. Drawn straight from the spiral's geometry, no vectoriser. |
| `spiral-logo-full.svg` | The vector full logo: the same polyline plus the square rectangle (`width="522" height="522"`, 6 px `#6B7690` stroke). |
| `AppIcon.iconset/` | The ten macOS iconset members (16, 32, 128, 256, 512 and `@2x` of each, sips-resized from 1024 masters). Every member above 32 px carries the full logo; the members at 32 px and below - `icon_16x16`, `icon_16x16@2x`, `icon_32x32` - carry the spiral-only mark, which stays legible where a 6 px square would collapse. |
| `AppIcon.icns` | The app icon, `iconutil -c icns` over the iconset; reopened and size-checked on every generation. |

## The Flow loader

`spiral-flow.gif` (on the `ground` token, 80 frames) and
`spiral-flow-transparent.png` (an animated PNG, 40 frames) are 512 px exports
of the Flow loader, one 1600 ms loop each. The app does not read them: it
draws the loader itself in `rust/crates/spiral-gpui/src/kit/loader.rs`.
Export them again after a change there (needs Pillow):

    uv run --no-project --with pillow python scripts/export-flow-loader.py design/assets

## How the mark is extracted

Per pixel, `alpha = clamp((min(R, G, B) - 170) / 85, 0, 1)`, colour white.
The white spiral (min = 255) keeps full alpha, while the square (min about
107) and the black ground (min = 0) drop out, so no trace of the square
survives in the mark assets. The spiral's outer curve is clipped at the left
edge of the source (its stroke runs past `x = 0` and the image cuts it); the
mark and the full logo reproduce that cut, keeping 12 px of transparent
padding around the cropped curve, so the tangent point reads as intentional,
not clipped.

## How the full logo is painted

The full-logo PNG is painted from the logo's known geometry, verified against
the keyed spiral and square of the source at generation time (intersection
over union, reported by the run): the Archimedean spiral `r = 23.6*theta +
12.05` about centre (387, 386) for `theta` in [-0.32, 16.34] rad clockwise on
screen, as a 15 px stroke with round caps, over the square ring whose outer
box is [123, 651) on both axes with a 6 px stroke. The SVGs carry the same
geometry: the polyline samples the centreline every 0.01 rad with two exact
endpoints, then the ring rectangle. Where the spiral crosses the square edge
it is drawn over it, as in the source.

## How the app icon is built

Two 1024 masters, sharing a plate: a near-black rounded square (a `ground`
`#09090B` to `#050506` diagonal, corner radius 229 ~= 22.4% of the size,
1 px `border` `#2A2A31` ring). The full-logo master scales the full logo
(spiral + square, white on the plate) to 635 px (about 62% of the width) and
centres it; the mark master does the same with the spiral alone. sips derives
the ten iconset sizes - the full master for every member above 32 px, the
mark master for `icon_16x16`, `icon_16x16@2x` and `icon_32x32` - and
`iconutil` packs them into `AppIcon.icns`. sips/iconutil missing (off macOS)
skips the icon steps with a warning; the `.icns` step therefore needs macOS,
the PNGs and SVGs do not.

Bundling the icon into the app bundle is issue ADR-0001 A7 (#32),
`scripts/bundle-macos.sh`, which copies this `AppIcon.icns` verbatim into
`Contents/Resources/Spiral.icns` and hard-fails the bundle step when that
would not yield a real icon - missing assets, or an icns not larger than
100 KB (issue #85; never silently ship a placeholder dock icon).
