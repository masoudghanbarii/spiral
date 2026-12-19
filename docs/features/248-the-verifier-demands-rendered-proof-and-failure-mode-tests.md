---
issue: 248
pr: 521
area: verify
status: shipped
date: 2026-12-14
---
# The verifier demands rendered proof and failure-mode tests

A pull request that touches a rendered surface — desktop app views, UI
components, styling, rendered assets — is held by the verifier unless its
description shows a screenshot or video of the rendered result; a headless
author can instead declare `visual-evidence: headless`, and the pull request
is held for human review rather than passed silently. A pull request that
touches updater, sandbox or rate-limiter/cache code must add failure-mode
tests for that area's known pitfalls (corrupt archives, symlinks, oversized
downloads and unsupported platforms; environment isolation, atomic result
writes and malformed input; LRU eviction and header parsing). Both gates
report into the verdict's structured evidence attributes, and what they miss
reaches the author in the feedback comment.
