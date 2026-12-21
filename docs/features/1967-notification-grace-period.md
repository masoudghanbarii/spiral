---
issue: 1967
pr: 2092
area: core
status: shipped
date: 2026-12-21
---
# notification grace-period gating for completion toasts

The notification scheduler gates desktop completion toasts on folded transitions into completion-family states (Merged, Released, Closed). Each completion type has its own grace duration (merged=120s, released=300s, closed=60s) to allow continuation runs to cancel pending toasts before they fire. The scheduler detects continuation runs within the grace window and cancels the toast, preventing premature notifications when work is still in progress. A pause/restore API handles stale snapshots without dropping or double-firing toasts. All scheduling logic is pure (no clock or I/O) per ADR-0001 D2, with time passed as a parameter.