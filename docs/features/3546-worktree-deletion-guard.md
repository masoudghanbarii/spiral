---
issue: 3546
pr: 7392
area: factory
status: shipped
date: 2027-01-02
---
# Worktree teardown refuses to silently discard uncommitted work

Before a worktree is removed, Spiral inspects uncommitted, staged and untracked changes in the worktree and explicitly inside its submodules, even when submodules are configured to ignore all changes. Clean worktrees delete as before, while dirty or unverifiable worktrees refuse with a list of every affected path and change kind (or a warning that cleanliness could not be established) until the operator explicitly confirms. Both `spiral worktree remove` and the desktop confirmation dialog enforce the same guard, and inspection never waits on remote refreshes.
