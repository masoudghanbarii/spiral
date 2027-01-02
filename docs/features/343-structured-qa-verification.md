---
issue: 343
pr: 2059
area: verify
status: shipped
date: 2026-12-19
---
# Structured QA verification with a pinned feature map

Operators can now run `spiral verify qa` to re-verify every known feature
whose code changed, each pinned to the exact commit its evidence was
measured against. A feature that breaks files a regression naming the
baseline it broke; a check that cannot run is surfaced as blocked
coverage rather than passing quietly; and behavior that differs on
purpose is annotated once so it stops being re-reported.