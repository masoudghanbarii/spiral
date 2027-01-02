---
issue: 3952
pr: 3958
area: ui
status: shipped
date: 2026-12-25
---
# A Settings switch without an effect says so instead of flipping

Settings switches that have nothing behind them yet no longer flip into an
unsaved no-op: the switch keeps the position the frames draw, and a click
reports "isn't built yet", like every other control on the screen. Nothing a
restart can silently undo.
