title: [ADR-0001 A6] Desktop app: factory view with modes, budgets, metrics and experiments

## Context

Phase A of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D8, D9, D10 and D15 first. They are the contract.

The factory view shows how the factory itself is doing: which capabilities act, what the metrics are per factory version, and which improvements are on trial.

## Preconditions

- The app shows the work-item list ([A2] is merged).
- `spiral-core` has the `metrics` module ([H1] is merged) and `effective_mode` ([V2] is merged).

If any is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `app`), pure

- `FactoryView { version, modes, budgets, metrics, by_factory, experiments, signatures }`:
  - `modes`: one `ModeRow { capability, configured, effective, shadow_streak }` per capability,
  - `metrics`: `FleetMetrics` over the last 30 items,
  - `by_factory`: metrics per factory version,
  - `experiments`: built from `experiment_started`, `experiment_kept` and `experiment_reverted` spans, an empty list when there are none,
  - `signatures`: the top 10 failure signatures when the `signatures` module exists, otherwise an empty list.
- `factory_view(factory, spans, scorecards) -> FactoryView`.
- `format_rate(Option<f64>) -> String`: a percentage with one decimal, or `n/a`.
- `Screen` enum (`WorkItems`, `Factory`) in `AppState`, with the message `ShowScreen(Screen)` and the effect `LoadFactory`.

### In `spiral-app`

- A "Factory" entry at the bottom of the sidebar switches the central panel to the factory view.
- Sections: factory version, capability modes (configured and effective, with the shadow streak), budgets, metrics for the last 30 items, a table of metrics per factory version, experiments with their status, and the top failure signatures with counts.
- When the factory files cannot be loaded, the view shows the validation errors.
- The palette gets the commands `show_factory` and `show_work_items`.

## Acceptance criteria

- [ ] `factory_view` is pure, with tests for the mode rows, the metrics, and the empty experiment and signature lists.
- [ ] A capability configured as `shadow` with enough shadow actions shows `on` as its effective mode.
- [ ] `format_rate(None)` returns `n/a` and `format_rate(Some(0.5))` returns `50.0%`.
- [ ] A UI test switches to the factory screen and finds one row per capability.
- [ ] A UI test finds the metrics table with one row per factory version.
- [ ] A UI test with invalid factory files finds the validation error text.
- [ ] The view renders with an empty trace store.

## Out of scope

- Changing modes or budgets from the app.
- Charts.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
