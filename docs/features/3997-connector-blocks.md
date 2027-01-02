---
issue: 3997
pr: 4345
area: core
status: shipped
date: 2026-12-26
---
# Connectors bring their own blocks

A connector's manifest now holds the blocks only it has, such as Slack's
message and Jira's update, and the word a factory line uses for it as a code
home or an issue source. The canvas's palette, the file's checks and the
published schema read them from there, so a new connector needs a manifest and
no change to the canvas.
