---
issue: 6119
pr: 7371
area: factory
status: shipped
date: 2027-01-02
---
# Prompt delivery confirmation for custom CLI agents

When Spiral hands a review note or operator prompt to a custom CLI agent with `prompt_delivery` set to `on`, the note is saved durably before launch and released only after the launched process is confirmed alive past its startup window. If the command is missing, misconfigured, fails to sign in or exits early, the note is returned to the holding area with a named reason and is never sent twice for the same attempt. Held, delivered and restored transitions appear in the trace and run view, and `shadow` records what would have happened without changing delivery.
