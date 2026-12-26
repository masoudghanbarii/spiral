---
issue: 1514
pr: 3928
area: ui
status: shipped
date: 2026-12-25
---
# Attention indicators foundation for missed notifications

The desktop app now tracks when work items enter failed, parked, or rolled-back
states, so the tray dot and taskbar badge can show unread attention when the
window is unfocused. Platform capability detection is centralized so the UI
doesn't scatter OS-specific checks. Unread state persists until explicitly
acknowledged, never clearing on focus alone.