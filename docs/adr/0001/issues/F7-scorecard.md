title: [ADR-0001 F7] Run scorecard and spiral score

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D8 first. It is the contract.

A scorecard is the deterministic summary of one run. It is the unit that fleet metrics, engine analysis and experiments are built from.

## Preconditions

- `spiral-core` has the `state` module ([F4] is merged).
- `spiral-exec` has the `ingest_github` module ([F6] is merged).

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `scorecard`), pure

`scorecards(spans: &[Span]) -> Vec<Scorecard>` for one item's spans. One scorecard per run number that has a `run_started` span.

A run's spans are those with its `run` number, plus spans without a run number whose `ts` lies between this run's `run_started` and the next run's `run_started` (or the end of the trace).

| Field | Definition |
|---|---|
| `item`, `run` | identity |
| `factory` | the `factory` value of the `run_started` span |
| `model` | `attrs.model` of the last `run_started` or `model_retry` span of the run |
| `fallbacks` | number of `model_retry` spans |
| `ci_runs` | number of `ci_completed` spans |
| `ci_red` | number of `ci_completed` spans with `conclusion == "failure"` |
| `first_pass_ci` | the first `ci_completed` of the run has `conclusion == "success"`. `null` when there is none. |
| `verdicts_failed` | number of `verdict` spans with `overall == "fail"` |
| `duration_s` | seconds from `run_started` to `run_finished`. `null` while in flight. |
| `time_to_green_s` | seconds from `run_started` to the first successful `ci_completed`. `null` when there is none. |
| `outcome` | `in_flight` when there is no `run_finished`. Otherwise `shipped` when a `pr_merged` span is in the run, `parked` when a `parked` span is, `answered` when the run succeeded with no pull request, and `failed` in every other case. |
| `finished_ts` | `ts` of `run_finished`, or `null` |

Timestamps are parsed by a small pure helper in `spiral-core` that converts an RFC 3339 UTC string to seconds since the epoch.

### In `spiral-cli`

- `spiral score [--item owner/repo#n]`: prints one JSON line per scorecard, for one item or for all.
- For every scorecard whose outcome is not `in_flight`, append a span with kind `scorecard`, stage `improve`, source `spiral`, `attrs` set to the scorecard, and `id` equal to `span_id("spiral", "scorecard:<item>:<run>:<finished_ts>")`. Running the command again appends nothing.
- `GET /api/scorecards` returns `{"scorecards": [...]}` for finished runs, newest first, at most 100.
- The dashboard's recent-runs view shows outcome, CI red count, fallbacks and duration.

## Acceptance criteria

- [ ] `scorecards` is pure and has a unit test for each field in the table.
- [ ] A run with `run_started` and no `run_finished` has outcome `in_flight` and `duration_s` null.
- [ ] A run with two `ci_completed` spans, failure then success, has `ci_runs` 2, `ci_red` 1 and `first_pass_ci` false.
- [ ] Spans without a run number are attributed to the run whose time window contains them.
- [ ] Each of the outcomes `shipped`, `parked`, `answered` and `failed` is covered by a test.
- [ ] `spiral score` run twice appends scorecard spans only the first time.
- [ ] `GET /api/scorecards` returns at most 100 entries, newest first, and `{"scorecards": []}` on an empty store.

## Out of scope

- Fleet-level metrics (that is [H1]).
- Cost in tokens or money. No source for it exists yet.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
