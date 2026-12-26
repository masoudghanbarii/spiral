# Observed lifecycle + cadence (evidence, 2026-12-12)

## Stage sequence (per run, from `daemon.jsonl`)

```
event_seen → queued → run_started → (model retries) → agent_exit → run_finished
```

The reporter posts the same chain onto the issue (start / progress ⧗ / done /
fail / summary), each carrying the anti-loop marker.

## Observed cadence on masoudghanbarii/spiral#40

Six consecutive runs (ledger rows, wall `duration_s` counted from ENQUEUE -
it includes queue wait, not only execution):

| run | finished (UTC) | duration_s |
|---|---|---|
| 261 | 02:20:56 | 10983.4 |
| 291 | 05:22:53 | 10956.9 |
| 321 | 08:25:20 | 10977.2 |
| 351 | 11:27:27 | 10962.5 |
| 381 | 14:30:05 | 10981.1 |
| 411 | 17:33:32 | 11035.9 |

- Every run ended `success` (exit 0) with the same verdict: *"Not actionable
  yet - precondition NOT met - docs/adr/0001/assets/daemon-snapshot/ does not
  exist on master"* (the ADR-0001 line 432 owner prerequisite). No branch, no
  PR, no CI run - correctness per the issue's own "no partial work" rule.
- ~3 h 03 m cadence, driven by re-triggers (`issues/labeled` fired once per
  cycle at the run's end) while the cooldown (420 s) had long expired - the
  cooldown bounds frequency, it does not dedupe content.
- Queue-wait share dominates: the runner is strictly serial and the queue
  held other issues' work; wall ≈ 2 h 20 m queue + ≈ 40 m execution per run.

## Failure and repair history (in scope for the D1 port)

- 2026-12-09: `runs_in_last_hour` compared a STRING `ts` against a float
  cutoff → `TypeError` on every webhook with recorded runs; the daemon was
  dead to events for ~22 h before a user report. Repair: read `ts_epoch`
  (float) with ISO-string fallback + malformed-row skip. **D1 lesson: the
  Rust intake must type-coerce persisted counters defensively - a poisoned
  ledger field must skip the row, never kill the handler.**
- The handler's errors are caught per-event (`handler_error` logged, event
  dropped) - a poisoned event never wedges the stream loop.

## Runtime posture

- Single process, managed by launchd (`com.issuesagent.daemon`), restarts via
  `launchctl kickstart -k gui/$(id -u)/com.issuesagent.daemon`.
- Loopback-only transport (smee SSE is the only egress besides `gh`); no
  inbound listeners.
- `opencode_path` pinned to `~/.opencode/bin/opencode`; PATH widened with
  `/opt/homebrew/bin` at startup (launchd gives a bare PATH).
