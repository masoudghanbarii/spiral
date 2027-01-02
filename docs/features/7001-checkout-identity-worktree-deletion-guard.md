---
issue: 7001
pr: 7363
area: fleet
status: shipped
date: 2027-01-02
---
# Checkout-identity guard for worktree deletion

Worktree listings and delete requests now carry a checkout identity read
from git checkout metadata, and deleting a worktree refuses with a clear
stale-checkout message when the checkout at that path was replaced since
it was listed. Requests without an identity still delete, stalled identity
reads are bounded by a deadline and shared per path, and multi-worktree
cleanup plans recheck each entry before removing it and never remove a
parent directory that still contains a refused child.
