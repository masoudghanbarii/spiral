# software_factory

<p align="center">
  <img src="docs/assets/spiral-logo.png" alt="Spiral — thin coil logo" width="160">
</p>

<p align="center">
  <a href="https://github.com/masoudghanbarii/spiral/actions/workflows/ci.yml"><img src="https://github.com/masoudghanbarii/spiral/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
</p>

<p align="center"><b>Spiral — the loop engine's mission control</b></p>

Lifecycle visibility for the agent fleet (the `issue-agent` daemon on this
machine): which issues have agents **assigned**, where in the lifecycle each
run sits — `event_seen → queued → run_started → (model retries) → agent_exit →
run_finished` — plus stream health and a local, loopback-only dashboard.

Re-scoped out of the issue-agent visibility ship by explicit user decision
(2026-12-09): *"let's create a new repository named software_factory and
implement the UI there"* / *"push this new repo to remote"*.

## Run (local, loopback only)

```bash
python3 scripts/agent_dashboard.py --port 8321
# open http://127.0.0.1:8321
```

Flags: `--port 8321`, `--bind 127.0.0.1` (loopback only — any other value
refuses with exit 2), `--ledger <path>`, `--logs-dir <dir>`,
`--daemon-log <path>`, `--daemon-dir <dir>`. Every flag has an env
override: `AGENT_DASHBOARD_PORT|BIND|LEDGER|LOGS_DIR|DAEMON_LOG|DAEMON_DIR`
(the daemon home is also discovered at `~/repositories/issue-agent`, or
`ISSUE_AGENT_DIR`). With no flags it reads, read-only:

- `<daemon>/logs/daemon.jsonl` (+ its `.1` rotation, plus the byte-identical
  `launchd.out.log` stdout mirror under the same dir — exact-duplicate lines
  are deduped);
- `<daemon>/state/ledger.json` (the daemon's `Ledger(LEDGER_PATH)` path) —
  auto-discovery of `ledger*.json` candidates under the daemon dir, all
  candidates listed in the payload as `ledger_sources`.

Malformed lines degrade to a `parse_errors` counter; the server never
crashes on a bad line. Missing sources (fresh machine) render empty
sections with `stream.health: "no-data"`. Huge logs are tail-read (last
5000 lines per file, last 2 MiB per file).

## `/api/lifecycle` contract

```json
{
  "in_flight": [],
  "queue": [],
  "recent_runs": [],
  "stream": {"health": "up", "last_open": null, "last_error": null, "gap_s": null},
  "daemon": {"pid": 0, "version": 1, "model_chain": [], "uptime_s": 0.0},
  "parse_errors": 0
}
```

## Layout

- `scripts/agent_dashboard.py` — thin stdlib HTTP server (binds 127.0.0.1 only)
- `scripts/agent_dashboard_core.py` — pure lifecycle logic (pairing, queue
  snapshot, assignment map, smee gap math) — the testable seam
- `rust/` — Rust rewrite of the dashboard (issue #7): a single crate
  (`spiral-dashboard`) mirroring both Python modules, tested by its own
  `cargo test` suites (see the Rust implementation section below)
- `tests/` — pytest suite (CI-only; hardware rule keeps pytest off this Mac)
- `.github/workflows/ci.yml` — CI on GitHub-hosted runners
- `docs/handoffs/` — driving handoffs in the NyxProtocol house style

## Direction

Spiral is becoming a Rust desktop app and an autonomous software factory. The decision record is [ADR-0001](docs/adr/0001-software-factory-in-rust.md), and its backlog is in [`docs/adr/0001/issues/`](docs/adr/0001/issues/). The factory definition is in [`factory/`](factory/).

## Status

Implemented (pairing, queue, stream health, CLI + config paths) and
CI-gated (`pytest` on ubuntu-latest — `master` pushes + PRs). Driving
handoff: `docs/handoffs/2026-12-09_agent_lifecycle_ui_handoff.md`. Release =
this repo's tagged artifact (no CD target; run locally per the section
above).

## Rust implementation (issue #7)

The same dashboard is also rewritten in Rust — `rust/` is a single crate
(`spiral-dashboard`, serde_json only, no serde derive — it operates on JSON
values directly to preserve the Python dict semantics exactly):

- `rust/src/core.rs` — port of `agent_dashboard_core.py` (pure logic: log
  parsing, run pairing/queue/stream/daemon builders, the `/api/lifecycle`
  assembly; identical contract keys, limits and flags, including
  `exited_not_recorded` / `stale_restart` / `runner_crashed` /
  `finished_without_started` handling, first-max tie-breaking and per-source
  log dedupe)
- `rust/src/server.rs` — port of the `agent_dashboard.py` server layer
  (CLI/env options with the same flags and `AGENT_DASHBOARD_*` env names,
  loopback-only bind that refuses foreign binds with exit 2, the same
  source-discovery rules, 2 MiB tail reads, one-thread-per-connection HTTP
  server with the same routes: `/`, `/index.html`, `/favicon.png`,
  `/favicon.ico`, `/api/lifecycle`, 404 JSON elsewhere, 501 for non-GET)
- `rust/src/page.rs` — the dashboard page, byte-identical to the Python
  constant
- `rust/tests/` — 1:1 mirrors of both Python suites
  (`tests/test_agent_dashboard_core.py` → `core_tests.rs`,
  `tests/test_server_contract.py` → `server_contract.rs`, including live
  HTTP round-trips on an ephemeral port), plus `tests/test_rust_port.py`
  which runs the Rust suites from pytest when a toolchain is present

Run it:

```bash
cargo run -p spiral-dashboard -- --port 8321        # binds 127.0.0.1 only
cargo test  -p spiral-dashboard                      # the mirrored suites
```

Documented deviations (strictly safer, unobservable with real daemon logs):
`to_epoch` accepts 1–9 fractional-second digits (Python ≥3.11 shape; Python
3.9 only allowed 3 or 6) and treats naive timestamps as UTC; non-finite
epochs resolve to null instead of poisoning sorts. The Python scripts remain
the CI-facing entry point (CI runs pytest); removing them is a follow-up
that needs a CI change (out of scope for the repo's workflow rules).
