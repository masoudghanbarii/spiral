---
issue: 1590
pr: 6878
area: core
status: shipped
date: 2027-01-01
---
# Trace-history backfills survive oversized pages and spans

When historical trace spans are read in pages for backfills or catch-up after downtime, pages that exceed a size limit are automatically split into smaller ones and retried. A single oversized span no longer drops or corrupts the rest of the batch: it is rejected with an explicit record while every other span is ingested in order. Pages are only written to the trace store after span identity, ordering and cursor checks pass, and re-running the same backfill never duplicates spans.
