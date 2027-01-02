---
issue: 1679
pr: 2941
area: core
status: shipped
date: 2026-12-22
---
# Windows setup hook script generation

Spiral now generates cmd.exe-safe setup hook scripts for Windows worktree runs, preserving percent and caret characters in paths and preventing batch file execution from compact cd forms.
