# Spiral terminology glossary

The shared source of truth for Spiral's domain vocabulary: the canonical
term, what it means, and the legacy spellings that must not spread into
new product copy. Every contributor, agent and reviewer should name a
thing the same way across the daemon, the trace store, the desktop app,
the JSON API and the docs.

A term's **canonical** spelling is the name the code and the product
carry today (`ItemState` variant, span kind, `factory.toml` table, type,
or file). **Aliases** are the older or informal spellings still seen in
traces, log copy or issue text - they name the same thing and are
catalogued here so a rename can find them; the migration checklist at
the bottom of the file tracks where each alias still reads.

The states below are the [`ItemState`] variants of
`rust/crates/spiral-core/src/state.rs` - a work item's lifecycle is never
stored, it is folded from the item's spans, and the fold's vocabulary is
what the dashboard chips (`status_chip.rs`), the `ItemState` API
serialisation (`snake_case`) and the issue reports all share.

## Work-item states

| Canonical | Definition | Known aliases |
| --- | --- | --- |
| Seen | An event about the item arrived; nothing has been queued yet. | `event_seen` |
| Queued | The intake admitted the item and the runner has not picked it up. | queued job |
| Planning | The item is in its planning phase: the agent is preparing its approach before building begins. | preparing plan, drafting |
| Building | A run is working on the item in its workspace. | in progress, in-flight |
| Verifying | The change's pull request is verified (CI and the verifier). | verified pending, checking |
| ReviewPending | The human review gate (issue #129): verification passed, the merge waits for a live approval. | review pending, awaiting review |
| Merged | The pull request merged; a release has not shipped it yet (unreleased). | merged-unreleased |
| Released | A published release ships the merged change. | shipped |
| Live | The watched release stayed healthy through its window. | healthy, deployed |
| Closed | The tracked issue closed without a shipped change to follow. | done |
| Answered | A run answered an ask successfully; no implementation was needed. | resolved |
| Failed | The run exhausted its budget without usable output. | errored |
| Parked | The loop set the item aside (a gate refusal or the retry budget), waiting for its un-park. | held, side exit |
| RolledBack | A degradation fired and the release was rolled back to the earlier tag. | rolled back |
| Interrupted | The harness ended a run - its limit killed it or a signal death stopped it (issue #217); a non-failure stop, the item waits for the retry. A run whose ownership was taken over or could not be read is interrupted too (issue #4679). | timeout, killed |
| Partial | The agent marked the work a deliberate split (issue #217): this run shipped only its portion, the rest belongs to later runs. | split |
| AwaitingInput | A mid-step checkpoint (issue #160): the agent asked its human a question and the run holds - the slot is free, an answer resumes it. | paused, checkpoint waiting |
| Blocked | An operational stop (issue #5188): a usage limit or a rejected credential holds the run. A timed wait ends by resume or cancel and alerts nobody; with no timed wait it is alerted like a failure and only a retry or requeue ends it. | usage limit, provider refusal |
| Stopped | An operator stopped the run and the runner saw its processes exit (issue #4678); queued work is held until it is resumed, continued or cancelled. | operator stop |
| Resuming | A resume of the stopped or interrupted run's provider session was accepted and the runner has not acknowledged it yet (issue #4678). | resume in flight |
| Continued | A new attempt carrying the interrupted run's context was accepted and has not started yet (issue #4678). | continuation |
| Archived | The operator shelved the item with an explicit archive (issue #189): the fold holds it archived - later ambient spans change nothing - until an explicit restore folds it back to the state it held at the archive moment. | shelved, on hold |

## Stages and facts (the trace vocabulary)

A **span** is one record in the trace store: `ts`, a `kind`, a
[`Stage`], a `source` and `attrs`. The **fold** (`state.rs`) turns an
item's spans into an [`ItemView`]; the store never stores a state, only
spans. A **fact** is a span the ingest appends after reading GitHub.

| Canonical | Definition | Known aliases |
| --- | --- | --- |
| Span | The trace-record unit, `ts/kind/stage/source/attrs`. | record |
| Stage | The pipeline phase a span belongs to: intake, build, verify, merge, release, deploy. | pipeline stage |
| Trace store | The append-only span store; reads never rewrite history. | ledger |
| event_seen | Intake saw an event for the item. | job_seen |
| run_started / run_finished | A run's begin and end records. | job_started |
| pr_opened | A pull request exists for the item's `agent/issue-<n>` branch. | PR opened |
| ci_completed | Every check of the PR's head SHA finished; `conclusion` reads success or failure. | CI done |
| verdict | The verifier's judgment (`overall` = pass/skip/fail/error) with criteria. | verification verdict |
| pr_merged | The pull request merged - recorded only when the merge gate allows. | merged |
| merge_blocked | The merge gate refused; `reason` is a stable class (below). | merge held |
| merge_commit_diverged | The head SHA diverged from the commit that was reviewed (issue #146). | commit diverged |
| review_requested / review_approved / review_rejected / review_dismissed | The review round's lifecycle, keyed by a round token. | review round opened |
| issue_closed / issue_reopened | The tracked issue's close and reopen facts. | |
| release_published | A release ships the item's merge. | release shipped |
| deploy_completed / deploy_healthy / rolled_back | The deploy watch's facts (issue #34). | |
| action_done / action_shadow / action_failed / action_abandoned | An executor action's outcome spans; the key is idempotent. | effect done |
| flag_evaluated / flag_gate_parked | The feature-flag gate's records (issue #238). | |
| permission_granted / permission_check | The permission manifest's records (issue #157, #246). | |

## Factory vocabulary (the `factory.toml` schema)

The **factory definition** (`factory/factory.toml`, ADR-0001 D9) is the
operator's single source of policy; unknown keys are errors.

| Canonical | Definition | Known aliases |
| --- | --- | --- |
| Modes | The `[modes]` capability ladder: verify, release, rollback, improve, intake, delivery, optimize, script (#201), scan (#287), result_delivery (#1966), subagent (#4682), agent_archive (#2115), outbox (#1594), prompt_delivery (#6119) - each off, shadow or on. | capability modes |
| prompt_delivery mode | `prompt_delivery = "on"`: a review note or operator prompt for a custom CLI agent is held in a durable prompt holding store before launch and released only after process liveness is confirmed past the startup window; early exit, missing binary, bad config or sign-in failure restores it with a named reason and never re-sends the same attempt, while `shadow` records the held, delivered and restored transitions it would take without changing delivery (issue #6119). | prompt holding store, delivery confirmation gate |
| subagent mode | `subagent = "on"`: a parent run spawns subagents - each with an identity, an inbox and a lifecycle state the trace store folds - actions needing approval serialize through one permission permit held only for its action, and the shared child-inbox lookup resolves once per change, outside the permit, serving every finishing subagent with exactly-once per-entry claims; terminal inboxes compact so the active lookup stays bounded (issue #4682). | shared child-inbox lookup |
| Outbox mode | `outbox = "on"`: the owner-notification outbox delivers resolved owner messages to the configured connector - the durable JSONL store dedupes every post on its deterministic id, so a retry, a replay or a restart posts exactly once; `shadow` records the resolved destination and payload without sending, `off` disables delivery (issue #1594). | owner notification delivery |
| agent_archive mode | `agent_archive = "on"`: an agent run may archive a work item it created - the ownership guard (the creating run only), the idle-work guards (an active run, an open pull request or an in-flight stage block) and the archived-only result restriction, all under the per-item row lock the manual start shares; `shadow` evaluates the guards and answers the decision without touching the trace, `off` refuses every run's archival (issue #2115). | guarded archival |
| Off / Shadow / On | The mode ladder (ADR-0001 D10): shadow records the rehearsal, on performs. | dry-run (shadow) |
| result_delivery mode | `result_delivery = "on"`: a delegating parent run delivers child results as batched digests - per-kind summaries plus trace-store references, never verbatim payload - so live-context bytes attributable to child results stay flat across wakes (issue #1966). | folded results |
| Scan mode | `scan = "on"`: every successful run's worktree is scanned for lockfile advisories (Go, PyPI) and each advisory is recorded as a `security_finding` span (issue #287). | dependency scan |
| Target | A `[[target]]` row: repo, default branch, release mode, review gate. | repo config |
| Review gate | `human_review` on a target: merges wait for a round approval (issue #129). | human review |
| Merge gate | The `[merge_gate]` tripwire's deterministic rules over the diff (issue #235). | merge tripwire |
| Merge policy | The `[merge_policy]` standing merge authorization (issue #229): which capability modes allow auto-merge, pinned-commit requirement. | merge authorization, standing authorization |
| Pinned commit | The exact SHA the verifier reviewed; the auto-merge refuses any other head (`verified_sha`). | pinned SHA, verified sha |
| Quality budget | The `[quality_budget]` ratchet of static metrics; only lowering moves it without a raise comment (issue #116). | ratchet |
| Frozen paths | The `[frozen]` globs agents must not edit; CI guards them. | frozen |
| Loop guard | The `[[loop_guard]]` webhook anti-run rules (issue #139). | |
| Diff guard | The `[diff_guard]` changed-lines ceiling (issue #243). | |
| Runbook | The `[runbook]` delivery/RSI/scheduled playbooks with hard gates (issue #231). | playbook |

## The daemon pipeline

| Canonical | Definition | Known aliases |
| --- | --- | --- |
| Intake | The webhook's admission checks (snapshot §7): rate, budget, queue depth; every skip names its reason. | admission |
| Work item | One `owner/repo#n` - the unit every trace, queue entry and run is about. | ticket (legacy in issue text) |
| Queue entry | One admitted run waiting in the runner's queue (`IntakeJob`). | job |
| Run | The queue entry in execution: builder prompt, model, workspace. | job (legacy) |
| Builder | The agent that implements; its worktree branch is `agent/issue-<n>`. | agent (when a run works) |
| Verifier | The second, independent agent that judges the diff (`prompts/verifier.md`). | reviewer (machine), CI |
| Reviewer | The human the review round is assigned to; a valid reviewer is a human with write access. | approver |
| Round token | The `r<N>-<sha>` token naming one review turn; approvals carry it. | token |
| Merge confidence | Issue #146's rule: the merge must be of the reviewed commit. | verified sha |
| Ingest | The pass that reads GitHub (and the daemon log) and appends facts; timestamps come from the fact, never the clock. | poll |
| Decide | The pure step that folds views into actions (`decide.rs`). | reactor |
| Executor | The step that performs an action under its capability's mode. | actor |
| Action key | The idempotency key of one effect; settled keys never repeat. | |

## Product surfaces

| Canonical | Definition | Known aliases |
| --- | --- | --- |
| Desktop app | The egui dashboard (`spiral-app`): queue, review ledgers, state chips. | dashboard, UI |
| State chip | The state pill component; its words pin the state names above (`status_chip.rs`). | status pill |
| JSON API | The `serve.rs` HTTP surface (`state`, `verdicts`, `decisions`…). | REST API |
| CLI | The `spiral` commands (`run`, `serve`, `factory check`, `verify quality`…). | |
| Reporter comment | The `agent-report.sh` comment on a run's issue; phases: queued, start, progress, warn, summary, done, fail. | issue comment |
| Phase | The reporter comment's phase label (above). | |
| Feature record | `docs/features/<issue>-<slug>.md` - a user-visible change's shipped record. | capability record |
| Capabilities index | `docs/capabilities.md`, generated from the feature records. | capabilities doc |
| Check-run twin | The GitHub check-run mirror of the `spiral/verify` status (issue #253). | check run |

<!-- MIGRATION CHECKLIST (issue #229: the alias audit; keep it honest as
     renames land). Each row names the alias, where it still reads, and
     what migrating it would mean. Nothing here is a pending rename -
     these are the deliberate internal spellings a rewrite must not
     introduce into product copy.

  1. "job" - the queue entry. Canonical: "queue entry" / "run" once it
     executes. Still reads in:
       - `rust/crates/spiral-core/src/intake.rs` (`pub struct IntakeJob`,
         `queue entry` in docs) - the type name is the intake's API;
         renaming it is a breaking change, so the glossary pins the
         mapping instead.
       - `rust/crates/spiral-exec/src/runner.rs` queue functions
         (`push`, `try_pop`, `pop_wait` over `IntakeJob`).
       - `scheduling` copy (deferred/capped/parked runs).
     Migration: none required now; new user-facing copy says "run"
     (or "queued run"), never "job".

  2. "ticket" - the rotation/lease record of one run's scoped token.
     Canonical: "credential lease" / "token ticket" (internal to
     `rotation.rs` and `credproxy.rs`).
       - `rust/crates/spiral-exec/src/rotation.rs` (`Ticket` type, the
         release/finish bookkeeping).
       - `rust/crates/spiral-exec/src/manager/runner.rs` local names
         (`ticket.finish()`, `lease.take()`).
     Migration: none required; it never reaches product copy. New copy
     says "credential lease".

  3. snake_case state spellings - the `ItemState` API serialisation
     (`review_pending`, `rolled_back`). Canonical in human copy: the
     state table's words (ReviewPending, RolledBack); the snake forms
     stay in the API/traces by contract (`serde(rename_all =
     "snake_case")`).
     Migration: never rename the wire spellings; the drift test
     (`tests/test_glossary_terms.py`) keeps the human words in sync
     with the enum.

  4. "shipped" - older copy for the Released state. Migration: prefer
     "Released" on the dashboard; "shipped" may stay in prose where it
     describes the delivery act, not the state name.

  5. "verified pending" / "checking" - older copy for Verifying.
     Migration: replaced wherever seen; the chip says "Verifying".
-->
