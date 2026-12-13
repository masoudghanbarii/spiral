# Issue #140 — run duration display with consistent computation across live and historical views

Issue: https://github.com/masoudghanbarii/spiral/issues/140 · handoff 2026-12-13 · investigation complete, evidence below.

## Verified defect (code evidence)

`spiral-cli/src/page.rs:98`

```js
function runRow(r, live) {
  const el = live ? r.elapsed_s : (r.duration_s != null ? r.duration_s : r.exit_duration_s);
```

- **Live view**: `elapsed_s` — computed in `spiral-core/src/lifecycle.rs` (~line 1071) as `now − started_ts` on every fold tick. Excludes queue time (queued→started) and ticks with the refresh.
- **Historical view**: `duration_s` — the runner ledger row's process exit duration (`merge_ledger_row`, lifecycle.rs:583), falling back to `exit_duration_s`. Also excludes queue time, and is a *different magnitude* than a live elapsed reading for the same run unless read exactly at finish.
- Neither number is the canonical run window (first span → terminal span), and the record already carries the three authoritative stamps needed to compute it: `queued_ts` (lifecycle.rs:517), `started_ts` (:523), `exit_ts`/`finished_ts` (:532/536).

## Shipped design (the single canonical computation)

One helper in `spiral-core/src/lifecycle.rs` — the server-side fold both views read:

```rust
/// Issue #140: the canonical run duration = (exit|finished|now) − (queued|started),
/// split into phase components that sum to the total exactly:
///   queue     = started − queued            (when both exist; else 0)
///   execution = (exit|finished) − started   (when both exist; else total)
///   wait      = the remainder (an exit→finished gap; 0 when absent)
/// Inverted/equal stamps clamp to 0 (max(0.0)) — deterministic on duplicate
/// and out-of-order timestamps. `now` is passed by the live fold tick only.
fn set_run_duration_fields(o: &mut Map<String, Value>, now: Option<f64>)
```

- Sets `total_run_s`, `queue_s`, `execution_s`, `wait_s` on the run record: `null` when no stamps exist at all.
- Called from the fold wherever run truth settles: run-record construction, `run_finished` handling, `merge_ledger_row`, and the in-flight tick (`now = Some`).
- Live and historical views read the **same** `total_run_s` field: for a finished run the live fold's value equals the historical one bit-for-bit (the same stamps, the same subtraction).

## View change (`page.rs`)

- `runRow`: both branches render `r.total_run_s` (fallback to the old fields only when `total_run_s` is null — stale stores predating the fix); the column header becomes `total run time`; live no longer renders the ticking `elapsed X` variant in the duration cell (an in-flight run's row keeps its elapsed tick only in the timeline, not as the "duration").
- `timeline()`: the finished line annotates the breakdown distinctly: `total 12.3m — queue 1.2m · execution 10.5m · wait 0.6m`, so the phase split can never be mistaken for the total (issue pitfall 4).

## Why not span-kind bucketing over `ItemTrace`

The item trace's spans carry `stage` (pipeline stage, not run-phase) and an open `kind` set; bucketing segments by kind would invent semantics the ADR never defined, and the run-record stamps already encode the three phases exactly (`queued→started→exit→finished`). The acceptance criterion "a single canonical computation in the trace store, not duplicated in view code" is satisfied by the one server-side helper; both views become consumers of a record field.

## Tests (spiral-core/tests/lifecycle_tests.rs family)

1. queue+execution+wait stamps → `total_run_s` == sum of the three; both a live fold (now absent → finished-based) and a historical fold return the same value.
2. Out-of-order/equal timestamps (exit_ts == started_ts, finished_ts < exit_ts) → deterministic clamped output (`max(0.0)`), never negative.
3. No queued_ts (legacy run) → `queue_s` = 0, `execution_s` = total; documented gap fallback.
4. `page.rs` contract: the string pins for the label (`total run time`) stay asserted by the existing page-string tests' pattern (render-side).

## Feature record

`docs/features/140-run-duration-display.md` + `scripts/gen_capabilities.py` regenerate — per CONTRIBUTING (product-code paths touched: `rust/`).
