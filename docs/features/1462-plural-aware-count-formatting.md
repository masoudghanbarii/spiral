---
issue: 1462
pr: 3942
area: core
status: shipped
date: 2026-12-25
---
# Plural-aware count formatting for UI status strings

All count-bearing labels, status lines, and toast messages in the desktop UI now use a shared plural-aware formatting helper. Counts render correctly for zero ("0 items"), one ("1 item"), and many ("2 items") — no more "1 items" or "1 sessions" bugs. The helper lives in `spiral-core::plural` and is ready for the upcoming session search feature.