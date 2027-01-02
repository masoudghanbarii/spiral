---
issue: 5940
pr: 7366
area: intake
status: shipped
date: 2027-01-02
---
# Line-bounded credential redaction in daemon spans

Credential assignments written inside daemon span strings are now stripped before they reach the trace store, its dashboard, and its JSON API. A credential label with an empty value no longer swallows text from the next line, and quoted, block-scalar, and repeated redactions are handled safely.
