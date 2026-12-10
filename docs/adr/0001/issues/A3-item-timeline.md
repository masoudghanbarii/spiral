title: [ADR-0001 A3] Desktop app: work-item detail with trace timeline, verdicts and scorecards

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D4 and D15 first. They are the contract.

Selecting a work item should answer "what happened to this issue?" without reading logs: every span in order, grouped by run and stage.

## Preconditions

- The app shows the work-item list ([A2] is merged).
- `spiral-core` has the `scorecard` module ([F7] is merged).

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `app`), pure

- `timeline(spans) -> Vec<TimelineGroup { run, rows }>`: spans grouped by run with the attribution rule from the scorecard module, groups ordered by first timestamp. Spans before the first run form a group with `run: None`.
- `TimelineRow { ts, stage, kind, source, summary, failure }`.
- `summary(span) -> String`: one line per known kind, for example `run_started` gives `run 11 started with <model>`, `ci_completed` gives `CI <conclusion> on <short sha>`, `verdict` gives `verdict <overall>: <passed>/<total> criteria`, `action_done` gives `<action kind> done`. Unknown kinds give the kind followed by up to 80 characters of `attrs`.
- `failure` is true for the kinds that produce a failure signature in ADR D8.
- `ItemDetail { view, groups, scorecards, criteria_results }`, where `criteria_results` comes from the latest `verdict` span.
- New message `DetailLoaded(ItemDetail)` and effect `LoadDetail(ItemRef)`, emitted when the selection changes.

### In `spiral-app`

- The inspector shows the selected item: header (glyph, reference, state, pull request number), then the latest verdict with one line per criterion and its evidence, then the scorecards as a small table, then the timeline.
- Timeline rows show time, stage, source and summary. Failure rows are visually marked. A group header shows the run number and outcome.
- Clicking a row expands it to show the span's `attrs` as formatted JSON.
- "Open on GitHub" opens the issue URL in the default browser.

## Acceptance criteria

- [ ] `timeline` and `summary` are pure, with a unit test for every known kind listed in this issue and one for an unknown kind.
- [ ] Spans without a run number that fall inside a run's window appear in that run's group.
- [ ] `failure` is true for a failed CI span and false for a successful one.
- [ ] A UI test selects an item and finds its run groups and summaries.
- [ ] A UI test finds each criterion of the latest verdict with its pass or fail mark.
- [ ] A UI test expands a row and finds a key from its `attrs`.
- [ ] An item with no verdict and no scorecard renders without error and shows "No verdict yet."
- [ ] No grouping or summarising logic lives in `spiral-app`.

## Out of scope

- The live run transcript (that is [A4]).
- Acting on the item (that is [A5]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
