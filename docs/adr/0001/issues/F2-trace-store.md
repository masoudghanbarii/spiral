title: [ADR-0001 F2] Span schema and the append-only JSONL trace store

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D3 and D4 first. They are the contract.

The trace store is the factory's memory. Every later feature reads from it or appends to it.

## Preconditions

- `rust/crates/spiral-core/Cargo.toml` and `rust/crates/spiral-store/Cargo.toml` exist on the default branch ([F1] is merged).

If this is not met, post one summary saying "blocked on [F1]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `span`)

- `Stage` enum: `Intake`, `Plan`, `Build`, `Verify`, `Merge`, `Release`, `Deploy`, `Run`, `Improve`. Serialised in lowercase.
- `ItemRef { owner, repo, issue }` with `parse("owner/repo#12")` and `Display` that produces the same form. Reject input without exactly one `/` and one `#`, or with a non-numeric issue.
- `Span { v, id, ts, item: Option<ItemRef>, run: Option<u64>, stage, kind, source, factory, attrs }` exactly as in ADR D4. `ts` is an RFC 3339 UTC string. `attrs` is a JSON object. `item` serialises as the string form or `null`.
- `span_id(source, raw) -> String`: FNV-1a 64-bit over the bytes of `source`, one `0x00` byte, then the bytes of `raw`. Output is 16 lowercase hex characters.
- `parse_line(&str) -> Result<Span, SpanError>` and `to_line(&Span) -> String` (one line, no trailing newline).

### In `spiral-store` (module `trace`)

- `spiral_home() -> PathBuf`: `$SPIRAL_HOME` when set, otherwise `~/.spiral`.
- `TraceStore::open(home)`: creates `traces/` and `cursors/` with mode `0700`.
- `append(&Span) -> Appended | Duplicate`:
  - a span with an item goes to `traces/<owner>__<repo>/<issue>.jsonl`,
  - a span without an item goes to `traces/_fleet/<yyyy-mm-dd>.jsonl`, using the date in `ts`,
  - files are created with mode `0600`,
  - a span whose `id` is already in the target file is not written and returns `Duplicate`.
- `read_item(&ItemRef) -> ItemTrace { spans, parse_errors }`: spans sorted by `ts`, then `id`. Malformed lines are skipped and counted.
- `read_fleet(date)` with the same return shape.
- `list_items() -> Vec<ItemRef>`, sorted.

Tests create their store under a unique directory in `std::env::temp_dir()` and remove it afterwards.

## Acceptance criteria

- [ ] `span_id("", "")` returns `cbf29ce484222325` and a test asserts it.
- [ ] `span_id` is deterministic, and changing either argument changes the result.
- [ ] A span survives `to_line` then `parse_line` unchanged, including `item: null` and nested `attrs`.
- [ ] `ItemRef::parse` accepts `a/b#1` and rejects `a#1`, `a/b`, `a/b#x` and `a/b/c#1`.
- [ ] Appending the same span twice writes one line and the second call returns `Duplicate`.
- [ ] A span for `owner/repo#5` is stored at `traces/owner__repo/5.jsonl`, and a span without an item at `traces/_fleet/<date>.jsonl`.
- [ ] `read_item` skips a malformed line, counts it in `parse_errors`, and still returns the valid spans in `ts` order.
- [ ] On Unix, created directories have mode `0700` and files `0600`.
- [ ] `spiral-core` gains no I/O (`tests/purity.rs` still passes).

## Out of scope

- Any ingest adapter (that is [F3]).
- Any CLI subcommand.
- Compaction, rotation or indexing of trace files.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
