---
issue: 1954
pr: 2097
area: ui
status: shipped
date: 2026-12-21
---
# The instruction composer's suggestions are keyboard-only (issue #1954)

The desktop composer offers suggested agent-facing text as inert ghost
text: clicking anywhere in the composer — including over a suggestion —
only focuses the field and places the caret, never inserts. A suggestion
is accepted with Tab alone, an accepted-but-unsent one can be undone
before submission, and a settings flag turns the inline suggestion layer
off without touching the accept gesture.
