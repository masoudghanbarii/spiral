---
issue: 697
pr: 7379
area: fleet
status: shipped
date: 2027-01-02
---
# Scoped credential custody and tool permissions for agent runs

Dispatched agents can only obtain their assigned fleet member's subscription credential through a task-scoped local broker socket that re-checks ownership and connection health on every release. Each task's tool permissions are declared up front, secrets and socket paths are stripped from child environments, and terminal or replacement events wipe ciphertext and clean up sockets. Writes inside the worktree cannot escape through symlinks.
