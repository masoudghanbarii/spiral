title: [ADR-0001 H1] Fleet metrics over windows, per factory version

## Context

Phase 4 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D8 first. It is the contract.

Fleet metrics are what the hill-climbing loop climbs. They decide whether a factory change is kept or reverted, so their definitions must be exact.

## Preconditions

- `spiral-core` has the `scorecard` module ([F7] is merged).

If this is not met, post one summary saying "blocked on [F7]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `metrics`), pure

`fleet_metrics(scorecards: &[Scorecard]) -> FleetMetrics`, over finished runs only (outcome is not `in_flight`). An item counts as shipped when one of its runs has outcome `shipped`.

| Field | Definition |
|---|---|
| `runs` | number of finished runs |
| `items` | number of distinct items |
| `items_shipped` | number of distinct shipped items |
| `first_pass_ci_rate` | runs with `first_pass_ci == true` divided by runs where it is not null |
| `verifier_pass_rate` | shipped runs with `verdicts_failed == 0` divided by shipped runs |
| `park_rate` | runs with outcome `parked` divided by `runs` |
| `fail_rate` | runs with outcome `failed` divided by `runs` |
| `escaped_defect_rate` | shipped runs with `escaped == true` divided by shipped runs. Treat a missing `escaped` field as false. |
| `runs_per_shipped_item` | `runs` divided by `items_shipped` |
| `median_duration_s` | median of `duration_s` over shipped runs |

A rate with a zero denominator is `null`.

- `last_n_items(scorecards, n)`: the scorecards of the `n` items that finished most recently.
- `by_factory(scorecards) -> Vec<(String, FleetMetrics)>`: grouped by the scorecard's `factory` value, ordered by the earliest `finished_ts` in each group.

### In `spiral-cli`

- `spiral metrics [--last <n>] [--by-factory]` prints JSON.
- `GET /api/metrics?last=<n>` returns `{"metrics": {...}, "by_factory": [...]}`.
- The dashboard page gets a "Factory metrics" section.

## Acceptance criteria

- [ ] `fleet_metrics` is pure and has a test for every field in the table.
- [ ] Every rate is `null` on empty input, and no division by zero can occur.
- [ ] In-flight runs are excluded from every field.
- [ ] The median of an even number of values is the mean of the two middle values.
- [ ] `last_n_items` selects by item, not by run, and keeps all runs of the selected items.
- [ ] `by_factory` returns one entry per factory version in chronological order.
- [ ] `spiral metrics` and `GET /api/metrics` return the same numbers for the same store.

## Out of scope

- Rollback rate. It is added with the release loop's data once [R2] is merged.
- Charts over time.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
