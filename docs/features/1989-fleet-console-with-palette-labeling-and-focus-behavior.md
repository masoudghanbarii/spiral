---
issue: 1989
pr: 0
area: ui
status: shipped
date: 2026-12-21
---
# The egui fleet console: command palette, per-run agent labeling, focus/poll/resize behavior

The fleet console now shows the full operator workspace with a command palette, per-run agent identity labels, and correct focus-aware polling behavior. Operators can use keyboard shortcuts to open work items, move through lists, and close panels; agent and session identities render beside runs; polling pauses when the window loses focus and resumes on focus; and the UI handles narrow-width layouts gracefully.