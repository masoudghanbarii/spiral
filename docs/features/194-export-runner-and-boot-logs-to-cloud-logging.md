---
issue: 194
pr: 764
area: fleet
status: shipped
date: 2026-12-16
---
# Runner and boot logs export to cloud logging

A runner host that stops unexpectedly now leaves an off-host trail: one
`[log_export]` table in the spiral home's `local.toml` turns the export
on — the provider's ops agent, the Spiral-owned `spiral-<host>-runner-logs`
scope and three pipelines (the runner's own service log, the *filtered*
system journal — runner units, kernel-OOM records, reboot/shutdown
records — and boot provisioning). A misconfigured export is refused.

Every leased sandbox and the daemon's JSON API carry the log scope, so an
operator walks from a failed run to the host logs a post-mortem reads, and
the API answers with the export's live state and the honest retention
verdict. The dedicated ops-agent config ships in the runner image ahead of
any runner binary bit so early boot output is captured; best-effort
install order, shutdown flush and retention are pinned by regression
tests — retention stays `unverified` until a pass observes logs surviving
both a host reboot and a host deletion against the current fingerprint.
