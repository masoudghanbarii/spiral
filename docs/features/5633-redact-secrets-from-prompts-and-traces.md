---
issue: 5633
pr: 7378
area: core
status: shipped
date: 2027-01-02
---
# Diagnostic secrets redacted from agent prompts, traces and dashboards

Failure logs, CI output, diffs and error text scrubbed of provider API keys, JSON Web Tokens, PEM private key blocks and bearer or credential-header values before they reach an agent prompt or context file. Stored trace spans and dashboard and JSON API views apply the same shared redaction independently, so credentials echoed by failed requests do not persist or render there.
