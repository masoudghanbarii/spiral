---
issue: 3914
pr: 3956
area: runs
status: shipped
date: 2026-12-25
---
# Derived JSON Schema from one declaration per schema

Factory definition files and ingested span shapes now check against shared declarations in `spiral_core::schema`: one declaration derives the JSON Schema document and runs the direct validation, an unrepresentable rule refuses with the field named, and an explicit null on an optional key validates as absent. `spiral factory check` gates the raw files through the declaration and the span validation consumes the span shape.
