title: [ADR-0001 F4] Work-item state fold and /api/workitems

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D5 first. It is the contract.

A work item's state is never stored. It is computed from the item's spans by a pure function. Every decision the factory makes later starts from this view.

## Preconditions

- `spiral ingest` exists and `spiral-core` has the `ingest_daemon` module ([F3] is merged).

If this is not met, post one summary saying "blocked on [F3]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `state`), pure

`ItemState` enum: `Seen`, `Queued`, `Building`, `Verifying`, `Merged`, `Released`, `Live`, `Closed`, `Answered`, `Failed`, `Parked`, `RolledBack`.

`fold(spans: &[Span]) -> ItemView`, where the input is one item's spans in `ts` order and `ItemView` has: `item`, `state`, `runs` (distinct run numbers), `last_ts`, `retries` (count of `verdict` spans with `attrs.overall == "fail"`), `pr` (from the latest `pr_opened`, `attrs.pr`), `head_sha` (latest `attrs.sha` on `pr_opened` or `ci_completed`), `unreleased` (state is `Merged` and there is no `release_published` span after the merge), `reopened` (an `issue_reopened` span exists).

Apply spans in order. Each kind sets the state as follows. Kinds not listed leave the state unchanged.

| Kind | New state |
|---|---|
| `event_seen` | `Seen`, only when there is no state yet |
| `queued` | `Queued`, unless the state is `Building` or `Verifying` |
| `run_started` | `Building` |
| `pr_opened` | `Verifying` |
| `verdict` with `attrs.overall == "fail"` | `Building` |
| `run_finished` with `attrs.status == "success"` and no `pr_opened` span so far | `Answered` |
| `run_finished` with any other status, when the state is `Building` | `Failed` |
| `pr_merged` | `Merged` |
| `release_published` | `Released`, only when the state is `Merged` |
| `deploy_healthy` | `Live` |
| `rolled_back` | `RolledBack` |
| `parked` | `Parked` |
| `issue_closed` | `Closed` |
| `issue_reopened` | `Seen` |

Several of these kinds are produced by later issues. The fold must already handle them.

### In `spiral-cli`

- `GET /api/workitems` on `spiral serve` returns `{"items": [...], "parse_errors": N}`. Each entry has the `ItemView` fields, with `state` in snake_case. Items are sorted by `last_ts`, newest first. The data comes from the trace store.
- The dashboard page gets a "Work items" section that lists item, state, runs, retries and last activity.
- `/api/lifecycle` is unchanged.

## Acceptance criteria

- [ ] `fold` is a pure function in `spiral-core` with one unit test per row of the table above.
- [ ] `queued` after `run_started` leaves the state at `Building`.
- [ ] A successful `run_finished` with no pull request gives `Answered`, and with an earlier `pr_opened` leaves the state unchanged.
- [ ] `issue_reopened` after `issue_closed` gives `Seen` and sets `reopened` to true.
- [ ] `unreleased` is true after `pr_merged` and false after a later `release_published`.
- [ ] `retries` counts only failed verdicts.
- [ ] Unknown kinds do not change the state and do not cause an error.
- [ ] `GET /api/workitems` returns items sorted newest first, and an empty trace store returns `{"items": [], "parse_errors": 0}` with status 200.
- [ ] The existing `/api/lifecycle` tests pass unchanged.

## Out of scope

- Producing the GitHub-derived kinds (that is [F6]).
- Any action or decision based on state (that is [V2]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
