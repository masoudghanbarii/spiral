# Intake rules - behavioral contract (snapshot of the Python `issue-agent` daemon)

Pipeline order, verbatim from `agent_daemon.py::EventHandler.handle()`. A
webhook event passes ALL gates in this order; any gate skips the event with a
logged reason (never silently drops it).

## 0. Transport

- GitHub → smee.io channel (SSE) → daemon `_connect` loop: `HTTPSConnection`
  GET with `Accept: text/event-stream`, socket idle timeout 120 s; reconnect
  with 1 s fixed delay on stream close, exponential backoff 1→60 s on
  connect failure. Events are SSE frames (`event:`/`data:`), keepalive
  comments (`:` prefix) ignored.
- The daemon processes `x-github-event` frames only. `ping` → logged +
  notified, no run.

## 1. Signature check (fail-closed)

- Header `x-hub-signature-256` (`sha256=<hex>`), HMAC-SHA256 over the body
  bytes with the configured `hook_secret`.
- smee relays a parsed body, so the original bytes are gone: the check tries
  four canonical re-serializations - `json.dumps(body, separators=(",", ":"))`
  for `ensure_ascii ∈ {False, True}` × `sort_keys ∈ {False, True}` - and
  accepts only an `hmac.compare_digest` match.
- Missing secret in config → signature check disabled (dev mode). Missing
  header → rejected.

## 2. Delivery dedupe

- Key: `x-github-delivery` GUID. Ledger file `state/ledger.json`
  (`deliveries` map, value = epoch seconds of first sight).
- Duplicate → skipped (`duplicate_delivery`).
- Retention: deliveries older than 7 days are pruned on every check.

## 3. Repository allowlist

- `body.repository.full_name` must be a key of `repos` (the map from
  `owner/repo` → local checkout path). Unknown → skipped
  (`repo_not_watched`).

## 4. Event + action allowlist

- Per event type: `issues` ⊇
  `(opened, edited, closed, reopened, assigned, labeled, status_changed)`;
  `issue_comment` ⊇ `(created, edited)` - configured keys; unknown event
  types allowed with an empty list (no actions pass unless configured).
- Action not in the allowlist → skipped (`action_not_subscribed`).

## 5. Anti-loop marker

- For `issue_comment`: if the comment body contains the runtime marker
  `<!-- issue-agent:autonomous-run -->` → skipped
  (`agent_self_comment`). Every comment the agent posts carries the marker,
  so the daemon never triggers on its own output.

## 6. No-op actions

- `noop_actions` config: `issues` → `(closed, status_changed)` skipped with
  `notify_only` (logged, notified, no run).

## 7. Per-issue cooldown

- Key: `"<owner>/<repo>#<issue>"`. Value: epoch of the last ENQUEUE for
  that key (not run completion).
- Gate: `now - last_run < cooldown_seconds` → skipped with
  `remaining_s` (cooldown). Effective `cooldown_seconds = 420`.

## 8. Hourly cap

- Count of ledger runs (all repos) whose `ts_epoch` ≥ `now - 3600`
  (type-coercing: float values, ISO-string fallback parsed, malformed rows
  skipped - the 2026-12-09 repair of the string-vs-float crash).
- Effective `max_runs_per_hour = 10`. Cap reached → skipped
  (`hourly_cap`).

## 9. Queue

- FIFO, capacity `max_pending_queue = 40`. Full → drop NEW
  (`queue_full_drop`).
- One consumer thread (runner) picks jobs serially - exactly one headless
  OpenCode run at a time, no concurrency.

## 10. Runner (post-queue, for D2's contract)

- Spawn per run in `issue-<n>-<timestamp>` worktree, cwd = the repo's local
  checkout, `--archived --format json`, prompt built from the issue body +
  triggering comment (≤ `ISSUE_AGENT_PROMPT_MAX` 60 000 chars).
- Model chain with fallback: `ollama-cloud/glm-5.3-flash:cloud` →
  `llamacpp/qwen4` (first green entry wins; each attempt logged).
- Timeout: `agent_timeout_minutes = 60` - process-group SIGTERM at the
  deadline, then SIGKILL after 3 s. Run record records exit code 124.
- Reporter: progress comments via `agent-report.sh` (max 3 `progress`, one
  mandatory `summary`), every comment carrying the anti-loop marker;
  notification via macOS `display notification`.
- Ledger: each appends `{ts, ts_epoch, run_id, repo, issue, event, action,
  status, model, models_tried, session, log, duration_s}` (cap 300 rows).
