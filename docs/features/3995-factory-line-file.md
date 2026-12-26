---
issue: 3995
pr: 4001
area: factory
status: partial
date: 2026-12-26
---
# The factory line as a file: `spiral.factory.yaml`

A project can write down how it ships software as steps in one YAML file.
`spiral factory line check` says what is wrong and on which line: unknown
blocks, steps that lead nowhere, loops without a limit, and anything that
looks like a secret. Editors can check it as you type with the published
schema. Nothing runs the file yet, and the canvas comes next.
