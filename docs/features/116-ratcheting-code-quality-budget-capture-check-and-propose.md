---
issue: 116
pr: 0
area: factory
status: shipped
date: 2026-01-04
---
# Ratcheting code-quality budget: capture, check and propose

The code-quality budget ratchets with the tree: capture measures allow/expect/unwrap/todo counts and writes the factory budget, check enforces it per ship, and propose prints the drift for the next capture — raise is logged with old/new values and the justification span.
