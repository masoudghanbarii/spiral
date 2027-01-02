---
issue: 1913
pr: 2100
area: core
status: shipped
date: 2026-12-21
---
# Usage credits with expiry tracking

Usage credits now carry expiry timestamps and state (active, expired, redeemed). The core library provides a single active-filter helper that must be used at every collection point to avoid counting expired credits as available capacity. Credits can be redeemed with time-of-action validation that rejects expired or already-redeemed credits with typed errors.