---
issue: 234
pr: 0
area: intake
status: shipped
date: 2026-02-08
---
# Stdout sanitization across chunk boundaries and the durable Git sync source storage

Stdout spans are sanitized across chunk boundaries (multi-chunk secrets and control characters are stripped whole), and the durable Git sync source storage records the delivery rows so the reconcile can resume.
