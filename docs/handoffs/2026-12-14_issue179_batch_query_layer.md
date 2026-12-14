# Issue #179 — batch query layer for the fleet listing endpoints (no more per-item reads)

Issue: https://github.com/masoudghanbarii/spiral/issues/179 · handoff 2026-12-14 · investigation complete, evidence below.

## Verified defect (code evidence)

Every trace-store listing path in the product reads **one item at a time** — a
`list_items()` sweep followed by a `read_item()` call per item, each call a
separate `open + read + parse` round-trip against a file that
`list_items` already walked past. On a slow or remote store home the open()
per item dominates a listing's latency, which is exactly the N+1 shape the
issue describes (100 items ≈ 100 separate reads; the file layout itself is
one file per item, ADR-0001 D4, so the *API-level* read count is the thing to
collapse).

Call-site audit (every loop that calls a single-item lookup; identifier type
in parentheses):

| # | Call site | Endpoint / surface | Reads per pass |
| --- | --- | --- | --- |
| 1 | `spiral-cli/src/serve.rs` `workitems_payload` (~1115–1131) `/api/workitems` + `collect_payload` (~682) `/api/lifecycle` sweep | queue snapshot (pipeline board) — fold `ItemView` per item + the delivery-quality sweep | N × `read_item` (`ItemRef`) |
| 2 | `spiral-cli/src/serve.rs` `scorecards_payload` (~1266–1280) `/api/scorecards` | run listing — finished scorecards | N × `read_item` (`ItemRef`) |
| 3 | `spiral-cli/src/metrics.rs` (~132, ~155) `/api/metrics` + `spiral metrics` | run listing (metrics window) — full-span sweep + per-item scorecards | N × `read_item` (`ItemRef`) |
| 4 | `spiral-cli/src/experiment.rs` (~54–63) `/api/experiments` + `spiral experiment list` | run listing (experiment ledger map, `BTreeMap<ItemRef, Vec<Span>>`) | N × `read_item` (`ItemRef`) |
| 5 | `spiral-exec/src/ingest_github.rs` `views_from_store` (~74–81), the reactor + runner's item→view map (`Vec<(ItemRef, ItemView)>`) | the runner's assignment map (which item is in which state, per pass) | N × `read_item` (`ItemRef`) |
| 6 | `spiral-cli/src/run.rs` `action_history` (~362), `link_defect_pass` (~406), `experiment_pass` (~494) | reactor pass reads (history + defect-link map + experiment ledger) | N × `read_item` (`ItemRef`) |
| 7 | `spiral-cli/src/score.rs` (~89–105) `spiral score` (all items) | run listing (scorecards, CLI edge) | N × `read_item` (`ItemRef`) |
| 8 | `spiral-cli/src/release_check.rs` (~106), `spiral-store/src/stage_history.rs` `scan_rows` (~59), `spiral-store/src/provenance.rs` `warm` (~110) | store scans behind `/api/stage_history`, release decisions, provenance warm | N × `read_item` (`ItemRef`) |
| 9 | `spiral-app/src/worker.rs` (~258, ~373, ~471) | desktop app fleet list / detail / factory view fold | N × `read_item` (`ItemRef`) |

Single-item-by-design callers (`trigger_state.rs`, `executor.rs:499`,
`provenance.rs::lookup`, `serve.rs` trace-download) name exactly one item and
keep `read_item`. Fleet-day reads (`read_fleet`) are already whole-day
single-pass.

## Shipped design (the batch layer, two seams)

**Seam 1 — the store's bulk read (`spiral-store/src/trace.rs`):**

```rust
impl TraceStore {
    /// Default chunk size (issue #179): 200 identifiers per read pass,
    /// safely under any backend's parameter limit (the pitfall names 250).
    pub const DEFAULT_CHUNK: usize = 200;

    /// Bulk read: accepts any collection of `ItemRef`, returns
    /// `BTreeMap<ItemRef, ItemTrace>`. Duplicates in the input collapse to
    /// one entry (map keys); missing items are ordinary empty traces.
    pub fn read_items(&self, items: &[ItemRef]) -> BTreeMap<ItemRef, ItemTrace>;
    /// Chunked form: identifiers are processed in chunks of
    /// `chunk_size` (default `DEFAULT_CHUNK`), one read pass per chunk,
    /// results merged transparently into one map in the input's
    /// (deduped) order.
    pub fn read_items_chunked(&self, items: &[ItemRef], chunk_size: usize)
        -> BTreeMap<ItemRef, ItemTrace>;
    /// Read-pass instrumentation (the N+1 test's evidence): how many
    /// item-read passes the store has issued (each `read_item`/`read_fleet`
    /// call costs 1; each chunk of a bulk read costs 1).
    pub fn read_passes(&self) -> usize;
}
```

- One chunk = **one read pass over the underlying storage** (single walk,
  every file in the chunk read once, parsed once). The per-chunk reads run
  across a small bounded worker pool (`std::thread::scope`, ≤ 8 threads)
  so the I/O and line parses overlap — the latency lever the issue asks to
  prove on a 100-item listing; the returned map is assembled on the calling
  thread, so ordering is deterministic regardless of scheduling.
- Parse errors aggregate per item exactly as `read_item` does (same
  `read_file` semantics: a missing/unreadable file is an empty trace).
- No change to the file layout or append semantics (ADR-0001 D4 intact);
  the store remains the only crate doing I/O (D2 intact).

**Seam 2 — the state fold's batch equivalent (`spiral-core/src/state.rs`, pure):**

```rust
/// Fold many items' spans in one pass: `fold_batch(&[ItemRef], &spans_by_item)`
/// → Vec<(ItemRef, ItemView)>, identical to folding each item's spans
/// individually in the same order.
pub fn fold_batch(...) -> ...
```

- Parity with `state::fold` is exact per item (same spans in, same view
  out); the callers keep their existing sort keys (`last_ts`, item).

**Rewiring (the issue steps 5–6):** the hot-path loops above are replaced by
one `read_items(&list)` + `fold_batch` per listing. The endpoints' JSON
shape, sort orders, error fallbacks and parse-error totals are unchanged —
verified by the existing server-contract tests plus new batch-parity tests.

## Pitfalls → tests (safety cases of § "Tests")

- **N+1 (≤ 4 reads for any N):** after appending spans to 100 items,
  `read_items` reports `read_passes` delta ≤ 4 (default chunk makes it
  exactly 1); a 600-item bulk read stays ≤ 4 (3 chunks at 200).
- **Chunking (600+ identifiers, no limit errors, nothing dropped):** a
  600-item store read in chunks of 200 returns all 600 entries, every span
  byte-identical to the single-item reads; an odd chunk (250) proves the
  boundary arithmetic.
- **Parity (order, dedup, edge cases):** for an item set with duplicates,
  one item, and zero items, the batch map equals the per-item `read_item`
  fold exactly (`spans`, `parse_errors`, `ItemView`), items dedup to one
  key, the returned order is the store's sorted order (`list_items`
  parity).
- **Empty input:** `read_items(&[])` returns an empty map and issues **zero**
  read passes (no queries, no panic).
- **Benchmark (3×):** an `#[ignore]`d timing test benches 100-item listing
  through the store: per-item loop vs `read_items`, reporting the measured
  ratio; run by hand for the release evidence (CI runs the deterministic
  pass-count proofs instead — wall-clock assertions are flake bait).

## Feature record

`docs/features/179-batch-query-layer.md` + `scripts/gen_capabilities.py`
regenerates `docs/capabilities.md` (product paths touched: `rust/`), digest
via `scripts/digest.sh` per docs/features/README.md.
