---
issue: 237
pr: 535
area: verify
status: shipped
date: 2026-12-15
---
# Commit-tied merge approval: a later push can never inherit the earlier verdict

A merge is now judged against the commit the verifier actually reviewed, not
the one the builder-side CI happened to cover last. Before, a push after a
passed verification kept its stale approval: a green CI run recorded on the
new head carried the merge through before the verifier re-judged anything.
One cycle verifies one commit.

- The merge gate refuses a head commit that differs from the SHA the newest
  `verdict` span judged (`merge_blocked`, `merge_commit_diverged`); the pass
  re-verifies the new head, and a later verdict of it lets the merge land.
- A status write GitHub refuses (HTTP 403/404) parks the item — no futile
  retries, no merge from an unpublished verdict; a later, published verdict
  clears the hold (`merge_blocked`, `verify_status_unpublished`).
- The run pass warns once per process, with in-flight work, when branch
  protection does not require `spiral/verify` — the operator duty
  documented in `factory/factory.toml`.
