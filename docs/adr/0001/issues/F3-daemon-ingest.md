title: [ADR-0001 F3] Ingest the issue-agent daemon log and ledger into the trace store

## Context

Phase 1 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D3, D4 and D12 first. They are the contract.

The daemon writes one JSON object per line to `logs/daemon.jsonl` (rotated to `daemon.jsonl.1`) and keeps run history in `state/ledger.json`. This issue turns those records into spans.

## Preconditions

- `rust/crates/spiral-store/src` contains the `trace` module with `TraceStore` ([F2] is merged).

If this is not met, post one summary saying "blocked on [F2]" and stop. Do no partial work.

## Scope

### In `spiral-core` (module `ingest_daemon`), pure

`daemon_line_to_span(raw_line, factory_version) -> Result<Option<Span>, SpanError>`:

- `ts` comes from the record's `ts`, normalised to UTC with a `Z` suffix.
- `kind` comes from the record's `kind`. A record without `kind` is an error.
- `item` is built from `repo` and `issue` when both are present, otherwise `None`.
- `run` comes from `run_id` when present.
- `source` is `"daemon"`. `id` is `span_id("daemon", raw_line)`.
- `stage`:
  - `Build` for `run_started`, `model_retry`, `agent_exit`, `run_finished`, `run_elapsed_warning`,
  - `Intake` for every other kind, including kinds this code does not know.
- `attrs` holds every other field of the record, unchanged, except that the keys `url`, `secret`, `token` and `hook_secret` are dropped at any nesting depth.

`ledger_run_to_span(run_object, factory_version) -> Option<Span>`: kind `ledger_run`, stage `Build`, source `"daemon"`, `id` from the canonical JSON of the row. A row without a usable timestamp returns `None`.

### In `spiral-store` (module `ingest`)

- `ingest_daemon(store, daemon_dir, factory_version) -> IngestReport { read, appended, duplicates, parse_errors }`.
- Reads `logs/daemon.jsonl.1` then `logs/daemon.jsonl`, then `state/ledger.json`. A missing file counts as zero records and is not an error.
- Keeps a byte-offset cursor per file in `cursors/daemon.json`. When a file is shorter than its cursor (rotation), reading restarts at offset 0. Duplicate spans are dropped by the store, so a restart is safe.

### In `spiral-cli`

- `spiral ingest [--daemon-dir <dir>]` runs one ingest pass and prints the report as one JSON line. The daemon directory is resolved the same way `spiral serve` resolves it.
- Until [F5] lands, pass the factory version `"unversioned"`.

## Acceptance criteria

- [ ] A `run_started` line with `repo`, `issue` and `run_id` becomes a span with the matching `item`, `run`, stage `build` and source `daemon`.
- [ ] A `smee_stream_open` line becomes a span with `item: null`, and its `attrs` has no `url` key.
- [ ] An unknown `kind` still produces a span with stage `intake`, and no field other than the redacted keys is lost.
- [ ] A line that is not JSON, or has no `kind`, is counted in `parse_errors` and does not stop the pass.
- [ ] Running the ingest twice over the same files appends zero spans the second time.
- [ ] After new lines are added to the log, the next pass appends only those lines.
- [ ] When the log file is replaced by a shorter one, the next pass reads it from the start without creating duplicates.
- [ ] A missing daemon directory yields a report with all counts zero and exit code 0.
- [ ] `spiral ingest` prints one JSON object with the keys `read`, `appended`, `duplicates`, `parse_errors`.
- [ ] All conversion logic is in `spiral-core` and is tested without touching the file system.

## Out of scope

- Reading per-run transcripts under `logs/runs/`.
- Any GitHub data (that is [F6]).
- Any change to the daemon.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to `serde`, `serde_json` and `toml` (ADR D13).
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
- Use inline fixture strings in tests. Do not read the real daemon directory in tests.
