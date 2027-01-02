---
issue: 216
pr: 547
area: delivery
status: shipped
date: 2026-12-15
---
# Installer archive and platform traps, progress-fold regressions

Delivery (`scripts/install.sh`) refuses the release-asset failure modes that
previously reached the unpack step unchanged: an unsupported platform before
the first request; an archive over the `SPIRAL_INSTALL_MAX_ARCHIVE_BYTES` cap
(default 2 GiB) before any unpack; an unpacked symlink escaping the version
directory (link and target named) while a legit relative link still installs;
and a corrupt asset that still passes SHA256SUMS failing the unpack with
cleanup. One paired failure-mode test per mode in `scripts/tests/install_test.sh`.

The progress queries are locked by regressions over the run-state fold in
`rust/crates/spiral-core/tests/lifecycle_progress_tests.rs`: the in-order
trail folds into one snapshot, out-of-order sources fold by stamp, partial
ingestion stays honest, unknown-run entries never attach to the open run,
duplicate lines ingest once, a cross-source duplicated prefix never opens a
second record. The issue's rate-limiter/LRU-cache criterion is inapplicable:
no such subsystem exists in this tree.
