---
issue: 1809
pr: 2113
area: core
status: shipped
date: 2026-12-25
---
# Store-test fixtures own fresh nanos-stamped temp directories

The shared-runner CI fleet recycles process ids across job attempts,
which made pid-keyed store-test buffer directories collide: a prior
attempt's accepted spec ids survived into a later run and the store
refused the re-install as a duplicate. Each store-test fixture now
owns a fresh nanos-stamped temp directory (created per call), so no
test depends on a stale temp root, and reruns cannot inherit another
attempt's installed ids. CI failed with "spec id qa-spec is already
installed" on PR #2113 before the change.
