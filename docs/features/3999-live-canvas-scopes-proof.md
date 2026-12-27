---
issue: 3999
pr: 4354
area: runs
status: shipped
date: 2026-12-26
---
# The canvas shows the run, the scopes and the proof

The canvas follows the line's newest run: the step at work, what a step waits for, the criteria that hold, how each trigger does. In the file view, the card about secrets shows what each step may touch, and "Save proof" writes what the run can show for itself. `spiral factory line scopes` and `proof` do the same in a terminal.
Part of #3999 and #3998. Stacked on the any-agent sessions PR.

- `spiral-core/src/factory_line/proof.rs` puts a run, its criteria with who proved them, and every action with its connector and scope into one document, JSON or Markdown. The runs of sub-lines stand in it as parts.
- `spiral-exec/src/line/shown.rs` reads the newest run, the triggers' health and the grants for the canvas, every 2 seconds while it shows.
- A run nobody drives any more says so; it does not look as if it still worked.

Kite frames: "Project - Factory blueprint", and "Project - Factory YAML" `0b3cfd01-5b4c-4bb1-80e9-5f461109b6fa`.

## Checked
- The standard line end to end against services in memory: 5 criteria proven, the actions in the proof, no path of the computer in it.
- The commands on a real run; `proof --check` refuses a proof with one word changed. Snapshots: factory-yaml 0 pixels, factory-blueprint and factory-busy 0.030% (limit 0.5%). factory-live and factory-yaml-scopes are new.
- Not checked: the system's save dialog, by hand.

## Decisions
- Kite has no frame for the scopes or the proof. The scopes take the place of the steps' list in the file view, in the same rows, and nothing in the frame changes until they are asked for.
- The proof has a digest, not a signature: anyone can change it and make a new digest. Only the run on the computer that has it settles that, and `--check` compares the two.
