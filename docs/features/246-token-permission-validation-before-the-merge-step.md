---
issue: 246
pr: 523
area: runs
status: shipped
date: 2026-12-14
---
# Token permission validation before the merge step

Before a run can reach the merge step, the runner now proves the daemon
token actually carries the permissions the merge needs: it introspects
the token's effective permissions (`gh api /installation`) and compares
them against the required-scope manifest in `factory.toml`'s `[merge]`
table. A token missing a scope — or one whose scopes cannot be
proven at all (a non-App token, a network failure) — stops the run
before anything is attempted, with a diagnostic naming every missing
scope and its required level, and the verdict rides a `permission_check`
span so permission failures read as their own class, never as code or
test failures.
