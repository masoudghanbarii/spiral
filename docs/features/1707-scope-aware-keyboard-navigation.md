---
issue: 1707
pr: 2932
area: ui
status: shipped
date: 2026-12-22
---
# Scope-aware keybindings: focus gating, MRU tab walks, platform-aware jumps

Keyboard shortcuts now resolve against a declarative, scope-aware registry:
while a text field or the command palette holds focus, screen-scope keys
(arrow navigation, Escape, tab walks) no longer fire — typing passes through
untouched — and resolution falls through from the innermost open scope
(palette, agent sheet, screen) outward, so a declined binding never swallows
the press. Tab switching walks a most-recently-used screen history
(⌘⇧T / ⌃Tab forward, ⌃⇧Tab back) that prunes stale entries, and the
⌘1…⌘8 screen jumps fire off macOS while being skipped on macOS, where the
OS owns those combos.