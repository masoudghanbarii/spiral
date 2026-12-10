title: [ADR-0001 H3] Experiment ledger: keep or revert factory improvements by metrics

## Context

Phase 4 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read section D8 first. It is the contract.

Every factory improvement is an experiment. After a trial window the metrics decide whether it stays. No person has to approve either outcome.

## Preconditions

- `spiral analyze` exists and `spiral-core` has the `signatures` module ([H2] is merged).

If this is not met, post one summary saying "blocked on [H2]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `experiment`), pure

- `Experiment { id, issue, signature_hash, started_ts, baseline, status }`, where `id` is the improvement issue's item reference and `status` is `Trial`, `Kept` or `Reverted`.
- `experiment_start(improvement_item_spans, scorecards, trial_items) -> Option<Experiment>`: when the improvement item has a `pr_merged` span, the experiment starts at that timestamp. Its baseline is `fleet_metrics` over the last `trial_items` items that finished before it.
- `experiment_decision(&Experiment, scorecards, trial_items, cfg) -> Pending | Keep { delta } | Revert { reasons }`:
  - `Pending` until `trial_items` distinct items have finished after `started_ts`,
  - the trial metrics are `fleet_metrics` over those items,
  - the primary metric is `runs_per_shipped_item` (lower is better),
  - guard metrics are `first_pass_ci_rate`, `verifier_pass_rate` (higher is better), `park_rate`, `fail_rate` and `escaped_defect_rate` (lower is better),
  - `Revert` when the primary metric got worse, or when any guard metric got worse by more than `improve.guard_delta` (new optional key, default 0.10, an absolute difference),
  - `Keep` in every other case,
  - a metric that is `null` on either side is ignored.
- `can_start(experiments) -> bool`: false while any experiment is in `Trial`.
- `revert_issue_body(&Experiment, reasons) -> String`: sections `## Context`, `## Scope` (revert the merge commit of the improvement pull request in a new pull request) and `## Acceptance criteria`, ending with `<!-- spiral:revert:<id> -->`.

### In `spiral-cli` and the reactor

- Spans, all with stage `improve` and source `spiral`: `experiment_started` (with the baseline), `experiment_kept`, `experiment_reverted` (with trial metrics and reasons). Each is appended once.
- `spiral run`: start experiments for merged improvement items, and decide experiments in trial. On `Revert`, emit `OpenIssue` with the label `factory-improvement` under capability `Improve`.
- `spiral analyze` opens no new improvement issue while `can_start` is false.
- `spiral experiment list` prints all experiments as JSON.
- `GET /api/experiments` returns the same list.

## Acceptance criteria

- [ ] `experiment_start` returns `None` before the improvement merges and a baseline afterwards.
- [ ] `experiment_decision` is `Pending` until the trial item count is reached.
- [ ] A worse primary metric gives `Revert`, and an equal or better one with stable guards gives `Keep`.
- [ ] A guard metric that worsens by more than `guard_delta` gives `Revert` with a reason that names it.
- [ ] Metrics that are `null` are ignored and cause no error.
- [ ] Only one experiment can be in trial at a time, and `spiral analyze` opens nothing while one is.
- [ ] Each of `experiment_started`, `experiment_kept` and `experiment_reverted` is appended at most once per experiment.
- [ ] A `Revert` decision opens exactly one revert issue whose body has an `## Acceptance criteria` list and the revert marker.
- [ ] In `shadow` mode no revert issue is opened.

## Out of scope

- Replaying past issues before the live trial.
- Statistical significance tests.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
