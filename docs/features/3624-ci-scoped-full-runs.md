---
issue: 3624
pr: 3624
area: repo
status: shipped
date: 2026-12-23
---
# The pull-request suite runs what the PR touches, on a warm runner

A pull request's `checks (full)` scopes the GUI track (gpui clippy,
tests, lockfile, gallery snapshot, design tokens) and the script tests
to the paths the pull request touched; missing scopes run everything,
so checks fail open. The rust gate keeps clippy and the tests and
drops the duplicate cargo check. The runner fallback for forks is the
warm self-hosted hmac machine (forks never receive the CI_RUNNER repo
variable), so an external contribution no longer falls onto a cold
hosted ubuntu runner.
