---
issue: 3996
pr: 4342
area: ui
status: shipped
date: 2026-12-26
---
# A factory canvas for each project

Factory in the Projects sidebar opens the project's line as cards: what starts
it, each step, the ways between them and what done means. Drag a block onto
the canvas, or a step to another place, and `spiral.factory.yaml` changes with
it; change the file, and the canvas follows. ⌘Z goes back, and Save writes the
file only when the line would run.
