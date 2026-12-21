---
issue: 1807
pr: 1807
area: ui
status: shipped
date: 2026-12-21
---
# Layered Escape Dispatch

Issue #1807: Esc should close the focused desktop pane but defer to open overlays, IME composition, and text editors. The egui desktop app now has a central escape dispatch system that ensures Esc closes the active pane from any focus position, but only after every open layer above it has had a chance to consume the key first.