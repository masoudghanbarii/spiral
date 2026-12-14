---
issue: 146
pr: 266
area: runs
status: shipped
date: 2026-12-14
---
# Workspace-scoped run isolation, provenance and the merge confidence gate

Every agent run acquires a unique workspace scope through a registry whose
teardown is bounded to its own id — a failed run's teardown cannot touch a
sibling. Retries after a focused fix are refused while the prior scope
still holds work, then run in a fresh scope carrying the parent link, so
prior state never re-triggers side effects. Scopes record per-run
provenance (model intended, model executed, fallback reason), and the
merge gate verifies the exact commit: a pull request whose head diverged
from the verified sha is blocked (`merge_commit_diverged`) and the run
parks, so unreviewed output cannot land.
