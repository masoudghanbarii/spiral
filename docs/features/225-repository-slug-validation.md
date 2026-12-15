---
issue: 225
pr: 543
area: intake
status: shipped
date: 2026-12-15
---
# Repository slug validation at every entry point

Every `owner/name` the pipeline accepts — the factory definition's
targets, a webhook payload's `repository.full_name`, a trigger rule's
repo scope, and the repository half of every `owner/repo#n` work-item
reference — is now judged by one validator, so a slug is refused for the
same reason no matter where it entered the pipeline. GitHub's special
dot-prefixed repositories (the organisation-wide `.github` configuration
repository among them) are explicitly valid, while path traversal
(`..`), all-dot names, off-alphabet text and over-length halves are
refused with a named reason; a webhook payload with a malformed slug is
skipped at intake with its own `bad_repo_slug` verdict instead of
slipping into worktree isolation, trace indexing or assignment mapping.
