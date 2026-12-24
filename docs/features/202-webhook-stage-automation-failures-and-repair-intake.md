---
issue: 202
pr: 757
area: intake
status: shipped
date: 2026-12-16
---
# webhook stage-automation failures surfaced and main-branch repair intake

A stage automation that fails while provisioning now says so: the hook
ledger carries a `Failed` state with the failure's class name only
(`create_failed`, `update_failed`, `secret_failed`, `list_failed` — no
stderr, no secret material), the claim releases with the record so a
retry claims at once, a success or a forced sync clears it, and
`GET /api/hooks` plus `spiral hooks status` read the kind. A cancelling
or finished run moves nothing: the gate denies mutations
(`run_closing`) while read-only keeps observing.

The PR loop's uncovered gap — a red default-branch run, where the
`ci_feedback` rounds have no pull request to follow — is the repair
intake: `spiral ci repair` decides created/already_tracked/repo_limit/
nothing_failed/wrong_branch, dedups per (branch, head), caps live
intakes at two per repo and appends the created (or once-per-head
capped) span under `--record` (ADR-0001 D4); #131/#258/#212/#108 predate it.
