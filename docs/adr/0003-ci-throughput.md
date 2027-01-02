# ADR-0003: CI throughput (and where the runners live)

- Status: ACCEPTED (owner decision 2026-12-25 - "create a PR and implement your
  recommendation and keep the details on the PR to have the history and reason of changes").
- Supersedes nothing; narrows nothing in ADR-0001. D14 (one CI script) and D16
  (PR full → master fast, release gate) are preserved exactly - this ADR
  explains how the same checks run FASTER and why some waits are accepted.

## Evidence (2026-12-24/25 sweep, all timestamps UTC)

- Single runner (`spiral-hmac`): burst 2026-12-24 23:37:40–56 opened **9 PRs in
  60 seconds**; with 16 ci runs in flight and a ~6 min full-check wall, the
  serial queue reached ≈ **96 minutes** for the last PR in the burst. Even the
  5-second `ci ok` job of `feat/gpui-fleet-parity` waited **37 minutes**
  behind its sibling (checks done 23:23, ok ran 23:55).
- Execution itself is healthy: full check = **5m55s** steady state
  (`feat/gpui-fleet-parity`, run 51676086831 - persistent
  `CARGO_TARGET_DIR=$HOME/.cache/spiral-ci/target` doing its job). The lag is
  QUEUEING, not the checks.
- **Phantom red**: run `51676335948` (`agent/issue-1565`) concluded `failure`
  with BOTH jobs never started (`started=-`): a claimed-then-dropped run on a
  busy runner. An agent then burns a fix-forward cycle on a run that never
  executed a line.
- Nyx-parallel finding same night (30+ ships): 8/60 runs cancelled in
  multi-branch bursts; two master-committed test breakages poisoned parallel
  ships for ~2h aggregate. Spiral gets the same scripted-cancel/rerun policy
  ahead of its own such night.
- Runner hardware measured 10× 2026-12-25 01:0x on this M5 Pro host: 18 cores,
  64 GB RAM, ~709 GiB free disk. Load 1m 14.5 / 15m 21.9 during the cross-repo
  burst (≈1.2× oversubscription, everything still completed). **Swap was
  16.7/17.1 GiB used** - memory is the binding constraint, not CPU or disk.

## Decisions

1. **Second runner, same host, split build cache.** `spiral-hmac-2` on
   `/Users/hmac` with labels `self-hosted,hmac,macOS,ARM64` (identical to
   runner 1 - jobs `runs-on` the `CI_RUNNER` variable, so **zero workflow
   edits** are needed; the scheduler balances by label). Its
   `CARGO_TARGET_DIR` is `$HOME/.cache/spiral-ci/target-2` set in the runner's
   env file: a concurrent cargo build must never share a target cache (lock
   contention), and cargo caches are per-OS disposable. The runner is the
   owner's infra action, not a repo file; registration commands live in
   `docs/runner-setup.md`.
   **Placement decision:** NOT hubuntu (production CD host; live trading stack),
   NOT GitHub-hosted (private repo; this account has recorded billing
   failures that made automated runs 4s-fail). This Mac, watched.
2. **RAM watch-and-drain guard.** With ~17 GiB swap nearly full, the operating
   rule is: if swap stays above ~24 GB or load >30 after runner 2 is active,
   `launchctl unload` runner 2 (or retire one Nyx runner) until the burst
   passes. The queue halving is worth slower individual tails; thrash is not.
3. **Shard the PR full-run into three parallel jobs** (`ci.yml`):
   `checks-fmt` (ci.sh `lint` - no compiles), `checks-cargo` (check + clippy +
   lockfile + factory), `checks-tests` (cargo test + script tests + pytest).
   The single-job path remains for master pushes (fast) and
   workflow_dispatch (full - release-gate proof 1). `ci ok` needs all four
   with `skipped` counted as pass for the lanes not in play, so run-level
   truth (`release_gate.sh` proof 2) is unchanged. `scripts/ci.sh` gains
   additive modes (`lint`, `cargo`, `tests`) built from the SAME step
   functions `full` runs - the shard union is exactly `full`; D14's
   "one entry point, run locally" holds.
4. **Scripted cancel policy + phantom-red rerun** (`ci-queue-hygiene` workflow
   + `scripts/ci_queue_hygiene.sh`, every 10 min): cancel only QUEUED runs of
   non-open-PR branches (zero work wasted); rerun once (attempt cap, ≤6h age,
   nothing newer in flight for the sha) for CANCELLED runs of open PRs AND
   Spiral-specific phantom failures where no job ever started. In-progress
   runs of open PRs are never touched.
5. **Kept, by decision:** same-branch supersede cancels (concurrency group),
   persistent cargo cache, `release_gate.sh` unchanged (run-level conclusion
   matching survives the rename), agent-frozen workflows now that the owner
   (2026-12-25, this ADR) has explicitly sanctioned these workflow edits.
6. **Not adopted:** GitHub-hosted guard/ok jobs (blocked on billing history -
   revisit only if Actions billing is fixed); staggering agent-PR opens at the
   issue-agent producer (out of repo files; open follow-up); vitest/pytest
   per-shard timing baselines (measure a week of post-change walls first).

## The full-check story this buys

Burst 2026-12-24 shape (16 queues × ~6 min serial) becomes: 3 shards × 2
runners → every PR's wall ≈ its slowest shard (~4–5 min) instead of
position-in-queue × ~6 min; two open-PR bursts drain roughly 2×. With runner
2's capacity, the ~1.2× oversubscription episodes end; cross-repo RAM spikes
are governed by the guard above.

## Follow-ups

- Measure a week of shard walls + runner-queue depths before touching vitest/
  pytest further (`gh run list --workflow ci.yml` durations).
- Retry runner-2 registration if the `/actions/runners/registration-token`
  endpoint recovers (it 404'd for BOTH repos 2026-12-25 after one Nyx success;
  recheck: `gh api repos/masoudghanbarii/spiral/actions/runners/registration-token -q .token` -
  may need a PAT with fine-grained `administration:write` for Actions).

## Amendment, 2027-01-02: one runner per batch

The owner decided that a `batch/` pull request runs the full checks in the single `checks`
job. The self-hosted runners share one Mac, so three shards competed for the same CPU and
each kept its own build cache. Forks, which run on hosted runners, keep the three shards.
Not measured side by side.
