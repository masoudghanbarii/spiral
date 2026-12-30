---
issue: 4959
pr: 5855
area: ui
status: partial
date: 2026-12-30
---
# Appearance and Features settings do what they say, or are gone

Choices are kept in `settings.json`; an unset key behaves as before. Wired:
ligatures, default mode, restore on startup, sticky header, quit warning and
quit on last window, changelog toast, shell and working directory, help block,
notifications, error underline and highlighting, middle-click paste, slash
commands, message line and audible bell.

Everything else on these pages had nothing behind it and is removed. Each
matrix row says why; `scripts/gen_settings.py` lists them in `REMOVED`.
