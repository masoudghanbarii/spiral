# Daemon reference snapshot — intake contract for D1 (Rust `spiral intake`)

**Provenance.** Captured 2026-12-12 from the working `issue-agent` daemon
(Python, outside this repo — path deliberately omitted: local topology) by its
maintainer agent, per the ADR-0001 Phase-5 owner prerequisite
(`docs/adr/0001` line 432: *"provide the daemon reference snapshot under
`docs/adr/0001/assets/daemon-snapshot/` before Phase 5"*), requested by
issue #40 (D1). Sources of truth, in order:

1. `issue-agent/agent_daemon.py` (sha at capture: the fix branch carrying
   the 2026-12-09 `runs_in_last_hour` string-vs-float repair)
2. `issue-agent/config.json` — the effective runtime values (recorded in
   `effective-config.json` *(removed from the public tree: carried host paths and the private watched-repo names)*; the webhook secret and relay URL are redacted
   here — they are credentials, not contract)
3. Observed behavior from `logs/daemon.jsonl` + `state/ledger.json`
   (recorded in `observed-lifecycle.md`), including six consecutive runs on
   spiral#40 (runs 261→411, each ~10,980 s wall including
   queue wait, spaced ~3 h 03 m apart).

**What D1 must absorb** (`docs/adr/0001` D1 row: "Rust intake: SSE, HMAC,
dedupe, cooldown, cap, queue"): the behavior in
[`intake-rules.md`](intake-rules.md) is the contract — the Rust intake
component reproduces these semantics, this time stateless-pure where the
Python implementation inlines them.

**What is deliberately NOT here.** `trusted_authors` enforcement: the ADR's
D13 TOML target (`trusted_authors = [owner]`, `sender` allowlist)
does not exist in the current daemon — trust is carried by (a) the HMAC
secret only the owner knows, (b) the repo allowlist in `repos`, and (c) the
anti-loop marker. The snapshot records that as current truth; D5/security
issues own the gap.

Contents:

- [`intake-rules.md`](intake-rules.md) — full behavioral contract, pipeline order included
- [`effective-config.json` *(removed from the public tree: carried host paths and the private watched-repo names)*](effective-config.json) — the literal effective values (secrets redacted)
- [`observed-lifecycle.md`](observed-lifecycle.md) — lifecycle, cadence evidence, failure/repair history
- [`factory-targets.json` *(removed from the public tree)*](factory-targets.json) — watched repos and their pipeline posture
