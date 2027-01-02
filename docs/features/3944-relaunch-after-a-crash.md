---
issue: 3944
pr: 3961
area: ui
status: shipped
date: 2026-12-25
---
# Relaunch after a crash opens at once

After the desktop app crashes or is force-quit, opening it again shows the window immediately instead of silently doing nothing for up to 30 seconds. A second launch while it is already running brings the existing window to the front instead of disappearing.
