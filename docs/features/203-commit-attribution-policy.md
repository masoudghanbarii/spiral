---
issue: 203
pr: 749
area: runs
status: shipped
date: 2026-12-16
---
# Commit attribution: the task owner authors the agent's commits

Every agent commit can now be authored by the person who owns the task. The
factory's optional `[commit_attribution]` table picks one of three modes:
`agent_identity` (the agent commits as itself, an optional email allowlist
enforced), `owner_author` (the resolved owner as the git author at commit
time) or `owner_author_with_trailer` (plus an advisory `Co-authored-by:`
line). Attribution happens at commit time; history is never rewritten.

Every run a policy governs records what its commits actually carried — the
mode, owner, author and committer — and, when the owner could not be
applied, the reason the run fell back to the agent identity (fallbacks
complete). The allowlist is enforced: a run whose worktree commits an
unapproved author fails before anything could publish, the item folds to
`Failed`, never opening, verifying or merging. The facts and violations ride
the JSON trace API and every scorecard; a policy-less factory is the exact
pre-#203 behavior.
