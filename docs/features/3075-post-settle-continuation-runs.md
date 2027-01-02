---
issue: 3075
pr: 7389
area: runs
status: shipped
date: 2027-01-02
---
# Post-settle continuation runs keep background agent work open

When an agent keeps working after its turn-settle response, Spiral now holds the run in a non-terminal `settling` state and tracks a linked continuation run instead of marking it completed. The run only finalizes once the continuation window drains or the agent signals final completion, and session teardown waits until that background work has closed. Continuation runs appear linked to their parent in the fleet list and item timeline, and factory budgets bound the continuation window and chain length.
