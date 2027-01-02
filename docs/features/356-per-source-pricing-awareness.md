---
issue: 356
pr: 2065
area: fleet
status: shipped
date: 2026-12-20
---
# Per-source pricing awareness for usage cost aggregation

When multiple sources report usage against the same model name, the system now tracks whether each source has a resolved price and preserves this information through aggregation. The `UsageEntry` struct carries a `priced` flag per source-model pair, and `aggregate_by_model()` groups entries by model while propagating unpriced status to the `ModelGroup` result.

The zero-cost zero-token guard prevents false-positive warnings: entries with no cost and no tokens are treated as legitimate no-ops and never trigger the unpriced flag, even when they lack a resolved price. This distinguishes missing pricing data from actual usage that represents no work.

The `usage_by_model` field in the metrics payload (available via both CLI and JSON API) exposes per-group unpriced status, allowing operators to see when usage totals may be incomplete due to missing pricing data for certain source-model combinations.