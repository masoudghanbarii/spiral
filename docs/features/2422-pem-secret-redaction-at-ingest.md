---
issue: 2422
pr: 7198
area: core
status: shipped
date: 2027-01-02
---
# PEM secret redaction for ingested traces (issue #2422)

Private keys written in PEM format, including labels with digits and dots such as PKCS7 and X.509 CERTIFICATE, are scrubbed before Spiral appends daemon or ledger spans to the trace store, and partial key blocks cut off mid-body are scrubbed too. Ordinary uppercase certificate diagnostics and the log context around a key block stay intact, and span and health payloads report how many redactions ran so operators can see scrubbing is active.
