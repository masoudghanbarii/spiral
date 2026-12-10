title: [ADR-0001 A2] Desktop app: fleet sidebar and work-item list with filters and search

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D15 first. It is the contract.

This is the app's home screen: every repo in the fleet on the left, and the work items of the selected scope in the centre.

## Preconditions

- `rust/crates/spiral-app` exists and `spiral-core` has the `app` module ([A1] is merged).

If this is not met, post one summary saying "blocked on [A1]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `app`), pure

- `Filter { repo: Option<String>, group: Option<StateGroup>, query: String }`, where `StateGroup` is `Running`, `Waiting`, `Done` or `Attention`, matching the glyph groups from [A1].
- `fleet(items) -> Vec<FleetRow { repo, running, waiting, attention, total }>`, sorted by repo.
- `visible(items, &Filter) -> Vec<&ItemView>`: filtered by repo, by group, and by a case-insensitive match of `query` against the item reference. Sorted by `last_ts`, newest first.
- New messages: `SetRepo(Option<String>)`, `SetGroup(Option<StateGroup>)`, `SetQuery(String)`, `SelectNext`, `SelectPrevious`. Selection moves within the visible list and stops at its ends.

### In `spiral-app`

- Sidebar: an "All repos" row and one row per repo with its counts and the glyph of its most urgent group (attention, then running, then waiting, then done). Clicking a row sets the repo filter.
- Central panel: a search field, four group toggles, and the visible items as rows with glyph, item reference, state, run count, retry count and relative time of the last activity.
- Clicking a row selects it. The up and down arrow keys move the selection. Escape clears it.
- An empty result shows "No items match."

## Acceptance criteria

- [ ] `fleet` and `visible` are pure, with unit tests for each filter and for the sort order.
- [ ] The query matches `owner/repo#12` on `repo`, on `#12`, and regardless of case.
- [ ] `SelectNext` and `SelectPrevious` stay inside the visible list and do nothing on an empty list.
- [ ] A UI test finds one sidebar row per repo with the right counts.
- [ ] A UI test clicks a repo row and sees only that repo's items.
- [ ] A UI test types a query that matches nothing and finds "No items match."
- [ ] A repo with an item in `Parked` shows the attention glyph in the sidebar.
- [ ] No filtering or sorting logic lives in `spiral-app`.

## Out of scope

- The item detail view (that is [A3]).

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
