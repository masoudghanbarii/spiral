# Agent lifecycle UI — loopback dashboard for the issue-agent fleet, shipped in a new dedicated repo (2026-12-09)

Status: **SHIPPED** — 15096bedc0773e543ac4420ad01567ac3162823e (2026-12-09). PR #1 merged after green CI (run 48419172769 + post-merge run 48419490768); released as `v0.1.0` (no-CD: release = tagged artifact; deployment = local run per README).

Scope: the NEW repo `software_factory` only (`edea10f` seed: stdlib server + pure core, ubuntu-latest CI). Non-goals: any change to the `issue-agent` daemon (`/Users/hmac/repositories/issue-agent/agent_daemon.py`, read-only source of truth), any production/cloud deployment, any non-stdlib dependency.

## Verbatim user scope decision (2026-12-09)

> *"let's create a new repository named software_factory and implement the UI there"*
> *"push this new repo to remote"*

The visibility UI was originally prototyped inside the issue-agent visibility work; the user re-scoped it into its own repository so it can ship independently.

## NO-DEPLOY clarification (contract of record for this repo)

**2026-12-11 (issue #56):** the Python dashboard files this handoff first shipped were removed once the Rust port took over; the dashboard now runs as **`spiral serve`** (pure logic in `spiral-core::lifecycle`), and the Rust suites (`spiral-core/tests/core_tests.rs`, `spiral-cli/tests/server_contract.rs`) are the single copy of every test named below. The commands and seams in this handoff are shown at their current Rust entry points.

**No CD target exists for this repo and none is created.** In `software_factory`, "release" = a **tagged artifact** (`v0.1.0` on `master` after a green CI gate). "Deployment" = **running the dashboard locally on hmac** (`spiral serve`, loopback-only). Deployment gate report line: `n/a — local tool, no deploy target; live verification = orchestrator post-restart probes`. Nobody should ever say "deployed"; the correct phrasing is "released + locally runnable".

## Incident (#38 silent-queue case)

On 2026-12-09 21:49–21:55 UTC, NyxProtocol issue **#38** produced zero visible agent activity while the daemon was actively working:

```
21:49:27 notify_only  issue=38 action=status_changed        (silently ignored, by design)
21:49:28 queued       issue=38 action=opened  queue_size=1  (in-memory queue, invisible)
21:49:28 skipped      issue=38 action=labeled reason=cooldown remaining_s=419.7
21:52:31 run_started  run_id=6 issue=38                     (3m03s after the queued line)
…no agent_exit / run_finished for run 6 until after the snapshot
```

Every hop is recorded in `issue-agent/logs/daemon.jsonl`, but **nothing renders it**: to explain "why did #38 do nothing for 3 minutes?" the user would have to hand-grep a JSONL log and mentally pair `event_seen → queued → run_started → agent_exit → run_finished` (including `skipped`/`notify_only`/`cooldown` branches, none of which ever reach the issue). Additionally, production logs already contain the cases this UI must tolerate: `run_id=1` was **reused 4×** on 2026-12-08 (two starts crashed with `runner_crash`, one finished 766s later), `agent_exit` lines carry **no run_id** (only repo+issue), and the smee stream had a multi-hour `gaierror` reconnect stretch (`smee_reconnect` every 60s) with *no* `smerecovered`-style marker in the daemon — the gap must be derived from open/error timestamps only.

## Required items and coverage matrix

| # | Item | Code seam | Test | Runtime assertion |
|---|------|-----------|------|-------------------|
| A1 | HTTP server binds loopback **only**; `--bind` with anything else refuses with exit 2 | `serve::resolve_bind` / `AgentDashboard` (`spiral-cli`) | `server_contract.rs::test_bound_host_is_loopback`, `::test_refuses_foreign_bind` | run `spiral serve --bind 0.0.0.0` → exit 2, no socket opened; `--bind localhost`/absent → bound to `127.0.0.1` |
| A2 | Per-line defense: malformed JSONL lines are skipped + counted, never crash the server | `core.build_lifecycle` per-line `try/except` -> `parse_errors` | `test_malformed_lines_count_and_skip` | live dashboard shows `parse_errors=N` warnbar, server stays 200 |
| A3 | Lifecycle pairing by `run_id`: started w/o finished = in-flight; `agent_exit` w/o `run_finished` = `exited_not_recorded`; model-retry chain on the run record; **run_id collisions tolerated** (attach by repo+issue recency, close exact-lifecycle match) | `core.pair_runs` | `test_pair_in_flight`, `::test_pair_finished`, `::test_pair_exited_not_recorded`, `::test_model_retry_chain`, `::test_pair_run_id_collisions` | run 6 for #38 appears in-flight at snapshot time; reused run_id=1 history pairs without double-close |
| A4 | Queue snapshot: FIFO-ordered, `queue_size` honored as position, **dedupe by delivery**, dispatched items drop out, `queue_full_drop` recorded | `core.queue_snapshot` | `test_queue_ordered_position_dedupe` | Queue section: ordered oldest-first with positions; #38's 21:49:28 queued line leaves the list once its run starts |
| A5 | Assignment map issue→in-flight run | `core.assignment_map` keyed `repo#issue` | `test_assignment_map` | In-flight section + assignments agree |
| A6 | Stream health from smee kinds only: `{smee_stream_open, smee_stream_error, smee_stream_closed, smee_reconnect, smee_ready}`; **gap_s = last_open − last_error** after open→error→open; `missed_window` human string; `smee_recovered` tolerated-absent | `core.stream_health` | `test_stream_gap_open_error_open`, `::test_stream_down_no_marker_kind`, `::test_stream_no_data` | Stream section flags the 2026-12-09 05:02 gaierror stretch with the real gap |
| A7 | Daemon info: `pid`, `version`, `model_chain`, `uptime_s` from the newest `started` line | `core.daemon_info` | `test_daemon_info_uptime` | Daemon section shows live PID/uptime after a daemon restart |
| A8 | Ledger truth: daemon builds `Ledger(os.path.join(SCRIPT_DIR, "state", "ledger.json"))` → default `issue-agent/state/ledger.json`; `--ledger` flag; auto-discovery of `ledger*.json` under the daemon dir; candidates listed as `ledger_sources` | `server.discover_sources` / `core.build_lifecycle(..., ledger_sources=...)` | `test_discover_sources_ledger_candidates` (in server contract), pairing merges ledger finish truth | `ledger_stats.runs_recorded` matches the ledger row count; `ledger_sources` shows `used` flag |
| A9 | Robustness: missing files on a fresh machine → empty payload + `health: "no-data"`, never a crash; huge logs → **last 5000 lines** tail; non-JSON skipped + counted | `core.parse_logs(tail=5000)`, build never raises | `test_missing_sources_no_data`, `::test_huge_log_tailed`, `::test_malformed_lines_count_and_skip` | start the dashboard with bogus paths → 200 + empty sections |
| A10 | CLI + env: `--port 8321 --ledger --logs-dir --daemon-log`; env overrides | `serve::load_options` (`spiral-cli`) | `test_load_options_env_overrides_won_by_cli` (server contract) | `AGENT_DASHBOARD_PORT=9000 spiral serve` binds 9000 |

## NO-DEPLOY gate (repeat of contract, for the report)

- Gate = green CI (`pytest` on ubuntu-latest). Delivery gate report line = `n/a — local tool, no deploy target; live verification = orchestrator post-restart probes`.
- Verification after ship = run locally per README; the orchestrator's post-daemon-restart probes own "is the live view correct".

## Pitfalls

- **Never bind anything but 127.0.0.1** — the daemon log contains repo contents and HMAC delivery ids; the dashboard must be loopback-only.
- **Do not trust `run_id` uniqueness** — `next_run_id()` = `len(runs)+1`, ids repeat after ledger pruning/restarts; pairing must key collisions by recency + repo/issue, and `agent_exit` has no run_id at all.
- **Do not invent a `smee_recovered` kind** — the daemon emits none (verified in source). Derive health purely from open/error timestamps; *tolerate* the kind if it appears later.
- **Pure core, I/O only in the server layer** — every function in `spiral-core::lifecycle` takes data, never paths (except the explicitly-allowed discovery helpers in the server).
- **No pytest on this Mac** (hardware rule) — tests run in CI only; local gates = `py_compile` + stdlib smoke fixtures.
- **Do not say "deployed"** — see NO-DEPLOY contract above.

## Runtime verification checklist (post-ship, local run)

1. `spiral serve` (no flags) → auto-discovers `issue-agent/logs/daemon.jsonl` + `state/ledger.json`; In-flight/Queue/Recent/Stream/Daemon all render with the real 2026-12-09 data.
2. `--bind 0.0.0.0` refuses with exit 2.
3. `parse_errors` stays 0 on the real log (it is all valid JSON); feeding a truncated/corrupt line bumps the counter without a 5xx.
4. After the next daemon restart, uptime resets and the stream opens a fresh `smee_stream_open` → Stream section turns `up`/fresh.

## Cross-links

- Daemon source of truth (read-only): `/Users/hmac/repositories/issue-agent/agent_daemon.py` (`log()` shape at `:58`, `Ledger` at `:106`, `run_started`/`model_retry`/`agent_exit`/`run_finished` at `:472-527`, smee kinds at `:254-298`).
- Incident evidence: `issue-agent/logs/daemon.jsonl` (#38 lines 2026-12-09 21:49–21:55 UTC; run_id=1 reuse 2026-12-08; smee gaierror stretch 2026-12-09 05:02 UTC).
- Seeded prototype this completes: seed commit `edea10f` (scripts + CI + README).
