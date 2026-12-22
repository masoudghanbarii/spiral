---
issue: 291
pr: 1147
area: core
status: shipped
date: 2026-12-17
---
# Git commit identity: the run's author and committer, by configuration

Every run's worktree commits now carry a configured author (and
committer) instead of whatever the builder machine's ambient global
git config held. The identity is spelled in the factory definition's
`[identity]` table — each target may override fields for its own
repository — or in the app settings' `identity` entry, resolved in
that fixed precedence and written into the worktree's local git
config before the agent spawns; a committer distinct from the author
rides the build child's `GIT_COMMITTER_*` environment. The run's
start span names where its identity came from (factory, settings, or
the ambient machine config), and a demanded-but-unresolvable identity
(`fallback = "error"`) refuses the run and blocks queueing at daemon
startup — never an unattributed or stranger-attributed commit.
