---
issue: 1579
pr: 3416
area: ui
status: shipped
date: 2026-12-24
---

# Sleep-state visuals for parked and sleeping workspaces

The core's `spiral-core::app::glyph()` gives `Parked` its own moon (`🌙`), and
the egui app shows it. `StateGroup::Attention` still drives counts, filtering
and fleet urgency; only the glyph differs. `Failed`, `RolledBack` and
`Interrupted` keep `⚡`.

**Changed 25 December 2026:** the owner asked for the app to match Kite 1:1, so
the GPUI Fleet screen paints parked as the frames draw it: `⚡` in the warning
color, at full strength, with the label "parked". The 55 % row dim
(`kit::SLEEP_DIM`) is gone.
