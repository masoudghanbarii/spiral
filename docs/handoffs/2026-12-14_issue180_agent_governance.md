# Issue #180 — agent governance principles with hard invariants and the anti-churn gate

Issue: https://github.com/masoudghanbarii/spiral/issues/180 · handoff 2026-12-14 ·
Status: PARTIAL slice in flight — the GOVERNANCE.md document, the anti-churn gate
(pure module + runner enforcement) and the stop-rule park are in this slice; the
improvement-PR protocol lands as documented intake rules in GOVERNANCE.md only.
Ship task note: final status PARTIAL — the issue stays OPEN with a scope note
when the slice merges.

## Scope decision (the ship task, not the issue's full ambition)

The issue's own agent-handoff asks for ten steps including full runtime wiring of
an improvement-PR protocol. The ship task narrows the deliverable to four
components and this slice lands them as:

1. **GOVERNANCE.md** — the governance principles, the pillars ranked, the hard
   invariants as testable numbered rules, the stop rule, and the improvement-PR
   intake protocol **as documented rules** (components 1, 3, 4-of-the-issue).
2. **The anti-churn gate** — a pure module in `spiral-core` plus the runner
   enforcement call site (component 2, in code).
3. **The stop rule** — the runner-loop park decision keyed on recent run
   classification (component 4 of the task's (a)–(d), in code).

The improvement-PR protocol stays documentation-only: no new factory table, no
new runtime wiring. The issue stays OPEN after the slice ships; the feature
record carries `status: partial`.

## Verified precedents (code evidence)

The gate mirrors issue #177's empty-run gate — commit `e44d616`:

- **Pure half**: `spiral_core::runner::empty_run_span` + `EMPTY_RUN_REASON`
  (`rust/crates/spiral-core/src/runner.rs` ~764-798), built on the crate-private
  `runner_span` (line ~522) which stamps `Stage::Build`, `RUNNER_SOURCE = "spiral"`
  and the item as `origin_ticket`.
- **Measured half**: `AgentRunner::worktree_commit_count`
  (`rust/crates/spiral-exec/src/agent.rs` ~449) — git read of `rev-parse HEAD`
  (the base) then `rev-list --count <branch> --not <base>` summed over every
  `opencode/<worktree>` branch (collision variants included, `worktree_branches`
  ~498). Any unreadable piece ⇒ `None` ⇒ **fail open** — never a false failure.
- **Runner call site**: after the chain walk, before any verdict is recorded
  (`rust/crates/spiral-exec/src/runner.rs` ~1196-1330). A measured zero flips
  the verdict to `failed`, the Done comment and issue close never fire (the
  `(Some((model, session)), true)` arm ~1268), the run's `run_finished` status
  says `failed`, and the `empty_run` span is appended only when measured.
- **Fold**: `state.rs` `"empty_run"` arm (~365) flips only a `Building` item to
  `Failed` — an item already verifying carries an earlier round's real work.
  `"parked"` (~399) folds to `ItemState::Parked` unconditionally.
- **Signature**: `signatures.rs` lists `empty_run` as a failing span (~94), its
  detail normalized from `attrs.error/status/note/reason`.
- **Classification precedent**: the CI optimizer's path classifier
  (`spiral_core::ci`, issue #118) — glob-matched categories. The outcome
  taxonomy (issue #257) lives in `scorecard::Outcome`
  (`app.rs` ~792-799 words it; `scorecard.rs` computes it pure from spans).
- **Recent-runs read for the stop rule**: the loop guard (issue #139) reads
  `state.runs_by_item_in_window(&item, now, window)` (`intake.rs` ~952). The
  park rule instead reads the item's own gate spans from the trace store at the
  park-decision point — no new store API.
- **Park precedent**: `parked_span` (`spiral-exec/src/executor.rs` ~853, private
  to that module) — kind `parked`, id keyed on the parking action. The runner's
  park span builds its own span on `runner_span` (kind `parked`, stage `build`)
  so the existing fold arm covers it untouched.

## The design the slice lands

**Pure module `spiral_core::governance`** (new `rust/crates/spiral-core/src/governance.rs`):

- `DiffSummary` — the measured five: `files_changed`, `lines_added`,
  `lines_removed`, `new_types`, `removed_asserts`.
- `ChurnClass` — `Substantive | Cosmetic | Speculative | CoveragePadding |
  MegaDiff`, decided in a fixed documented order (first match wins, every step
  a testable rule):
  1. `files_changed > MAX_FILES` or `lines_changed > MAX_LINES` ⇒ **MegaDiff**
     (the hard ceiling; default 25 files / 1500 lines).
  2. `removed_asserts ≥ 1` ⇒ **CoveragePadding** (an accepted run may not
     delete assertions — the anti-fluff invariant).
  3. `new_types ≥ 2` and `lines_removed == 0` ⇒ **Speculative** (types declared
     before anything exercises them).
  4. `files ≥ 4` and `lines_changed ≤ 8` ⇒ **Cosmetic** (a sweep of trivial
     edits across many files).
  5. otherwise **Substantive** — the only accepting class; the gate never
     speculates forward: a diff it cannot label churn passes, and an
     unmeasurable worktree fails open (`None` ⇒ no verdict, like #177).
- `stop_rule(history: &[ChurnClass], park_after)` — parked when the last
  `park_after` consecutive runs were all non-Substantive (default 2).
- `anti_churn_span(item, run, worktree, class, summary, note, ts, version)` —
  attrs carry `reason` (`anti-churn`, the signature detail), `class`, the five
  counts, the `worktree`, the `note`; plus `governance_parked_span(...)` —
  kind `parked`, reason `anti-churn-parked`, the recent classes it saw.
- `PARK_AFTER_REJECTED_RUNS = 2`, `MAX_FILES = 25`, `MAX_LINES_CHANGED = 1500`
  — module constants, documented (the factory gains no new table; the frozen
  paths of `factory/factory.toml [frozen]` and `factory/invariants.toml` are
  referenced by GOVERNANCE.md, never duplicated).

**Measured half** (`spiral-exec/src/agent.rs`): `AgentRunner::
worktree_diff_summary(&self, repo_dir, worktree) -> Option<DiffSummary>` with a
default `None` (fail open). The real builder reads `--numstat` per worktree
branch beyond the base (the exact counts), and pattern-scans a bounded `-U0`
diff for new type declarations on added lines (`struct|enum|trait|type`) and
assertion removals on deleted lines (`assert|assert_eq|assert_matches|panic|expect|unwrap`).
The scan runs only when numstat totals sit under the MegaDiff ceiling — a
megadiff is decided by its counts alone; the cap keeps an unbounded patch read
impossible.

**Call site** (`spiral-exec/src/runner.rs`, on the #177 model, after the chain
walk, before the verdict): skip when the empty-run gate already failed the run
or the agent never started; read `DiffSummary`; on a rejected classification
flip the verdict to `failed`, take the `(Some, gate)` failure arm (no Done
comment, no close, fail-comment names the gate and the class), append
`run_finished` with `failed`, then append the `anti_churn` span. After the
span: read the item's trail from the store, collect the recorded classes in
run order (unreadable trail ⇒ no park), apply `stop_rule`, and when parked
append the `governance_parked` span — the fold's existing `"parked"` arm
folds the item `Parked`, so no re-run is picked up.

**Tests**: `rust/crates/spiral-core/tests/governance_tests.rs` (the
classification table, precedence, stop rule, span shapes), state/signature fold
additions in the existing suites, and `runner_loop_tests.rs` gates (substantive
accepted; cosmetic/megadiff rejected with no Done comment; repeated rejections
park the item; unreadable diff fails open — the fake's configurable answer
mirrors `worktree_commit_count`'s).

## Hard rules honoured

- Frozen: `.github/workflows/**`, `scripts/ci.sh`, `scripts/release_gate.sh`,
  `scripts/release.sh`, `factory/invariants.toml` — untouched.
- The quality ratchet (`factory/factory.toml [quality_budget]`) moves only under
  the logged-raises policy (issue #137) if the gate's tests grew
  `panicking_calls`.
- Feature record `docs/features/180-agent-governance.md` + `gen_capabilities.py`
  before CI; `status: partial`.
