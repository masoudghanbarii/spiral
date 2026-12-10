title: [ADR-0001 D1] Rust intake: webhook stream, signature check, dedupe, cooldown, cap, queue

## Context

Phase 5 of ADR-0001 (`docs/adr/0001-software-factory-in-rust.md`). Read sections D1, D12 and D13 first. They are the contract.

Intake is the first half of what the Python daemon does. This issue ports it to Rust behind a capability that stays off, so nothing changes at runtime until the owner cuts over.

## Preconditions

- `spiral run` and the executor exist ([V2] is merged).
- `docs/adr/0001/assets/daemon-snapshot/` exists on the default branch. It holds the owner-provided reference copy of the daemon's intake rules.

If either is not met, post one summary saying what is missing and stop. Do no partial work.

## Scope

### In `spiral-core` (module `intake`), pure

- `parse_sse(chunk_lines) -> Vec<SseEvent>` for `text/event-stream` framing.
- `verify_signature(secret, body_bytes, header) -> bool` for `X-Hub-Signature-256`, using the `hmac` and `sha2` crates and a constant-time comparison.
- `IntakeState { deliveries, last_run_by_item, run_timestamps, queue }`.
- `admit(event, &IntakeState, &Factory, now) -> Admit::Queue(job) | Admit::Skip(reason) | Admit::NotifyOnly`, applying in this order: repo is a factory target, action is subscribed, delivery id not seen before, the sender is in `trusted_authors`, an issue comment does not contain the daemon marker, the action is not notify-only, the per-item cooldown has passed, the hourly cap is not reached, the queue is not full. Each skip has a named reason.
- Span constructors for `event_seen`, `queued`, `skipped`, `notify_only`, `queue_full_drop`, `stream_open`, `stream_error` and `stream_recovered` (with the gap in seconds), all with source `spiral`.

### In `spiral-exec` (module `stream`)

- `trait EventSource` that yields lines. `CurlEventSource` runs `curl -sS -N -H "Accept: text/event-stream" <url>` and reads its output. It reconnects with a backoff from 1 to 60 seconds. `FakeEventSource` for tests.

### In `spiral-cli`

- `spiral intake` runs the intake loop and appends spans. It refuses to start unless `[modes] intake = "on"`.
- The relay URL and the hook secret are read from `$SPIRAL_HOME/local.toml`. They are never logged and never written to a span.
- New optional keys under `[budgets]`: `cooldown_seconds` (default 420) and `max_pending` (default 12).

## Acceptance criteria

- [ ] `verify_signature` accepts a correct signature, rejects a wrong one and a malformed header, and has a test with a known vector.
- [ ] `admit` has one test per skip reason, in the order given.
- [ ] An event from a login outside `trusted_authors` is skipped with the reason `untrusted_author`.
- [ ] A comment that contains the daemon marker is skipped.
- [ ] The same delivery id is admitted once.
- [ ] `parse_sse` handles multi-line `data:` fields and ignores comment lines.
- [ ] After a stream error and a reopen, one `stream_recovered` span carries the gap.
- [ ] `spiral intake` exits 2 when the `intake` mode is not `on`.
- [ ] The relay URL and the secret appear in no span and no log line.
- [ ] `hmac` and `sha2` are the only new crates.
- [ ] No test spawns a process or uses the network.

## Out of scope

- Running agents (that is [D2]).
- Stopping or changing the Python daemon. The owner performs the cutover.

## Rules for the implementing agent

- CI is `scripts/ci.sh`, and the workflow runs exactly that script. If `cargo` is on your PATH, run `scripts/ci.sh full` before you push and `scripts/ci.sh fix` to format. If it is not, push early and read the CI log; a failed run uploads `ci-artifacts` with `rustfmt.patch` (apply with `git apply`) and the regenerated `Cargo.lock`.
- Do not edit `.github/workflows/**`, `factory/invariants.toml`, `scripts/ci.sh` or `scripts/release_gate.sh`.
- Third-party crates are limited to those allowed by ADR D13.
- `spiral-core` stays free of I/O, clocks and process spawning (ADR D2).
