---
issue: 2958
pr: 2958
area: ui
status: shipped
date: 2026-12-23
---
# The GPUI shell has a command palette

Cmd+P opens a palette over the app. Typing filters the commands, Up and Down
move the selection, Enter runs the focused command (Fleet, Work items, or
Inspector), and Esc closes it. The same key handler owns Cmd+1/2/3, so the
keyboard shortcut skeleton lives in one place.
