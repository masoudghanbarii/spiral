---
issue: 214
pr: 623
area: fleet
status: shipped
date: 2026-12-15
---
# runner-fleet credential lifecycle and selection integrity (#214)

A long task no longer fails at publication because its startup credential
died mid-run. The fleet's credential pair is rotated on elapsed time or
proximity to expiry (the old token revoked only after the new credential is
installed), every refresh failure is classified before any stored token
changes — transient failures keep the tokens and resync with backoff,
permanent rejections require re-authorization, contention waits — the logs
are scrubbed of token material, a read-only repository never accepts a
write scope, recovery waits on an in-flight tool call instead of
duplicating it, and a publication gate refreshes proactively so the pull
request still opens. In the fleet board, the user's repository choice now
outlives a runner disconnect: a picked repo keeps its row (shown offline)
while items are gone, and the selection is never retargeted to other
repositories.
